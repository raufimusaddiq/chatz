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
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local, TimeZone, Timelike};

use chat_core::{
    AVATAR_TICK_BUDGET, AppAction, AppState, AuthInput, AuthState, AvatarOwner, AvatarQueue,
    AvatarRef, ChatProvider, CoreError, DiskCache, Drafts, EchoDecision, EchoHolds, FetchOutcome,
    HistoryShift, MediaEvent, MediaFetcher, MediaKey, MediaService, MediaSettings, MediaVariant,
    MessageContent, MessageId, MessageStatus, Platform, PlatformStatus, ProviderEvent, Room, RoomId,
    RoomRecord, SEARCH_PAGE_MAX, Settings, Store, StoreJob, StoreWriter, SyncPhase, UnifiedMessage,
    WhatsAppBackend, WindowState, burst_individual, burst_summary, compact_badge_label,
    date_separator, echo_matches_otid, exhausted_after_fetch, fetch_history_settles,
    fetch_history_throttled, group_continues, history_fetch_allowed, inbox_cmp, is_live_message,
    local_id, local_send_message, notifications_allowed, notify_decision, notify_on_new_row,
    open_writer, own_message_while_shifted, platform_status, relink_clears_local,
    relink_next_auth, relink_notifies_removal, room_record, row_badge_label, seed_purge_needed,
    send_timeout_settle, toast_body, toast_preview, typing_emits, whatsapp_backend_selection,
    whatsapp_history_missing, window_capacity,
};
use provider_sidecar::{
    AvatarUrlFetcher, InstagramMark, InstagramProvider, MessengerMark, MessengerProvider,
    SidecarConfig, WhatsAppMark, WhatsAppProvider,
};
use provider_slack::{SlackAppConfig, SlackCommand, SlackFetcherHandle, SlackMark, SlackProvider};
use provider_telegram::{
    TelegramCommand, TelegramConfig, TelegramFetcherHandle, TelegramMark, TelegramProvider,
};
use provider_whatsapp::{
    WhatsAppCommand as NativeWhatsAppCommand, WhatsAppProvider as NativeWhatsAppProvider,
};
use qrcodegen::{QrCode, QrCodeEcc};
use rune::tok::{self, Theme, motion, radius, space, type_};
use rune::{
    AppSpec, ClipboardContent, Cx, El, FileDialogOptions, GrowthSpec, Key, KeyEvent, ScrollSpec,
    Span, SystemMaterial, Taskbar, TextEdit, TextStyle, Tray, TrayEvent, TrayIcon, TrayItem,
    TraySpec, Tx, Waker, WindowHandle, auto_grow, col, el, row, text, text_input,
};
use tokio::sync::mpsc;
use zeroize::Zeroize;

pub mod design;

#[cfg(debug_assertions)]
mod demo;

/// Bounded provider -> UI channel (BLUEPRINT 7D: no unbounded channels).
const CHANNEL_CAPACITY: usize = 256;

/// Messages per older-history page (BLUEPRINT 7D).
const HISTORY_PAGE: u32 = 50;

/// Backstop for a provider fetch that never reports done.
const HISTORY_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Live search runs this long after the last keystroke.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

/// T-29: a send with no provider ack within this window fails its row.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// T-29: pending-marker cap. Past it the oldest marker is failed instead of
/// kept, so the set can never grow without bound.
const PENDING_SEND_CAP: usize = 64;

/// T-29 review round 2: bounded otid index cap. Past it the oldest recorded
/// ack id is dropped, so the index can never grow without bound.
const OTID_INDEX_CAP: usize = 32;

/// T-29: one outbound typing signal per quiet window (law `typing_throttled_*`).
const TYPING_QUIET_MS: i64 = 3_000;

/// T-29: how long an inbound "X is typing..." stays in the header.
const TYPING_VISIBLE_MS: i64 = 6_000;

/// T-29: the attachment size cap. A bigger file shows a notice, never a send.
// ponytail: one cap for every platform (Telegram/WhatsApp/Slack all accept
// it); raise per-platform when a provider's real limit bites.
const MAX_ATTACHMENT_BYTES: u64 = 25 * 1024 * 1024;

/// T-29: the static emoji set the picker offers. Rendered through the system
/// font fallback (USE RUNE note).
const EMOJI: [&str; 32] = [
    "😀", "😄", "😁", "😆", "😅", "😂", "🤣", "🙂",
    "😉", "😊", "😍", "😘", "😜", "🤪", "🤗", "🤔",
    "😐", "😴", "😪", "😷", "🤑", "😎", "🥳", "😭",
    "😤", "😱", "🤯", "👍", "👎", "👏", "🙏", "💪",
];
/// T-36: a poll frame applies at most this many provider events. The rest
/// waits for later frames; none are dropped.
pub const UI_FRAME_EVENT_BUDGET: usize = 128;

/// T-36: a poll frame spends at most this long draining events, so painting
/// and input keep happening during a large import.
pub const UI_FRAME_BUDGET: Duration = Duration::from_millis(8);

/// T-36: during bulk sync the tray/taskbar total and the room list refresh at
/// most this often (coalescing, not per message).
const UNREAD_PUBLISH_INTERVAL: Duration = Duration::from_millis(250);

/// Whether a frame may take one more event: both the event cap and the ~8 ms
/// wall-clock budget hold. Events left over are processed in later frames;
/// none are dropped. Mirrors `frame_takes` in spec/LAWS.bend.
///
/// LAW: ui_event_budget
/// LAW: ui_event_budget_no_drop
pub fn frame_may_take(applied: usize, elapsed: Duration) -> bool {
    applied < UI_FRAME_EVENT_BUDGET && elapsed < UI_FRAME_BUDGET
}

/// T-36 FIX: bounded UI-side overflow buffer for writer jobs the queue could
/// not take. Jobs are retried FIFO at the top of each frame; beyond the cap
/// they settle synchronously (the old degradation path), never blocking.
const PENDING_CAPACITY: usize = 128;

/// T-36 FIX: writer jobs held while the queue is full. Retried in FIFO order
/// at the top of each frame; the UI never blocks and nothing is dropped.
enum PendingJob {
    /// A message not yet queued; reduced once the writer takes it.
    Message(UnifiedMessage),
    /// A room record whose queue push failed; queued on retry.
    Room(RoomRecord),
    /// A contact metadata upsert whose queue push failed.
    Contact {
        platform: Platform,
        owner: RoomId,
        full_name: Option<String>,
        push_name: Option<String>,
    },
    /// An avatar upsert whose queue push failed.
    Avatar {
        platform: Platform,
        owner: RoomId,
        avatar: Option<AvatarRef>,
    },
    /// A status update whose queue push failed.
    Status(Platform, RoomId, MessageId, MessageStatus),
    /// A platform purge whose queue push failed.
    Purge(Platform),
}

/// The outcome of handing a writer job to the queue.
enum JobPlaced {
    /// The queue took it.
    Queued,
    /// Queue full, worker alive, overflow buffer has room: held for the next
    /// frame.
    Held,
    /// Worker gone or overflow buffer full: the caller settles it now with
    /// its own synchronous write.
    SyncNow,
}

impl PendingJob {
    /// The writer job this held entry stands for (quit drain path).
    fn into_store_job(self) -> StoreJob {
        match self {
            PendingJob::Message(message) => StoreJob::Message(message),
            PendingJob::Room(record) => StoreJob::Room(record),
            PendingJob::Contact {
                platform,
                owner,
                full_name,
                push_name,
            } => StoreJob::Contact {
                platform,
                owner,
                full_name,
                push_name,
            },
            PendingJob::Avatar {
                platform,
                owner,
                avatar,
            } => StoreJob::Avatar {
                platform,
                owner,
                avatar,
            },
            PendingJob::Status(platform, room_id, message_id, status) => StoreJob::Status {
                platform,
                room_id,
                message_id,
                status,
            },
            PendingJob::Purge(platform) => StoreJob::Purge(platform),
        }
    }
}

/// T-36 FIX: queue one writer job with bounded degradation: queued -> held
/// for the next frame -> settled by the caller. Never blocks.
fn queue_job(s: &Ui, build: impl FnOnce() -> StoreJob) -> JobPlaced {
    if s.store_writer.as_ref().is_some_and(|writer| writer.push(build())) {
        return JobPlaced::Queued;
    }
    let writer_gone = s
        .store_writer
        .as_ref()
        .is_none_or(|writer| !writer.alive());
    if !writer_gone && s.pending_jobs.len() < PENDING_CAPACITY {
        return JobPlaced::Held;
    }
    JobPlaced::SyncNow
}

/// The per-OS Go sidecar, built by `build.rs` and embedded so end users install
/// one thing (T-16, BLUEPRINT 8C.4). `provider-sidecar` extracts and
/// sha256-verifies it before every spawn.
static SIDECAR_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wa-sidecar-image"));

/// Mock provider -> UI events, applied by `poll` on the UI thread.
static WAKER: OnceLock<Waker> = OnceLock::new();

/// The screen drawn this frame. The Welcome screen opens when no account is
/// connected; Settings is reachable from the sidebar and the welcome card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Main,
    Welcome,
    Settings,
}

/// T-34: which field a local validation error belongs to. Errors are only set
/// after a submit attempt, never on first render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthField {
    Username,
    Password,
    Code,
    Cookies,
}

/// T-34: everything that identifies the sign-in surface. A change clears the
/// shared secret fields and re-masks them.
type AuthContext = (Platform, Option<Platform>, Screen, AuthState);

/// T-29: one in-flight send. `req_id` is the provider's request id; the
/// provider's ack/failure is routed back to `local_id` by it, never by room
/// order. The deadline is the ack timeout (law `send_timeout_fails`).
#[derive(Debug, Clone)]
struct PendingSend {
    req_id: MessageId,
    local_id: MessageId,
    platform: Platform,
    room: RoomId,
    deadline: Instant,
}

/// T-29: the message the composer is replying to. The quote bar shows
/// `label` + `preview`; the send passes `message_id` to the provider.
#[derive(Debug, Clone)]
struct ReplyTarget {
    message_id: MessageId,
    label: String,
    preview: String,
}

/// T-29: a file picked for attachment, shown as a chip until it is sent.
#[derive(Debug, Clone)]
struct PendingAttachment {
    path: PathBuf,
    name: String,
    size: u64,
}

/// T-29: the inbound typing indicator, with the wall-clock ms it expires.
#[derive(Debug, Clone)]
struct TypingState {
    platform: Platform,
    room: RoomId,
    name: Option<String>,
    until: i64,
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
    /// T-34: reveal the Meta password field instead of masking it.
    auth_reveal_password: bool,
    /// T-34: a local "empty field" error, set only after a submit attempt.
    auth_field_error: Option<(AuthField, &'static str)>,
    /// T-34: the (platform, state) whose first field already got focus.
    auth_focus_state: Option<(Platform, AuthState)>,
    /// T-34: fingerprint of the sign-in surface. Any change zeroizes the
    /// shared secret fields and re-masks them.
    auth_context: Option<AuthContext>,
    /// Latest Meta challenge/failure detail (`challenge:totp`,
    /// `rate_limited:60`, `unsupported`, ...), shown in the panel.
    auth_detail: Option<String>,
    /// Per-platform wall-clock cooldown after a 429. No submit before it ends.
    meta_cooldown: BTreeMap<Platform, i64>,
    events: mpsc::Receiver<ProviderEvent>,
    events_tx: mpsc::Sender<ProviderEvent>,
    telegram: Option<TelegramProvider>,
    whatsapp: Option<WhatsAppProvider>,
    /// T-49: the native whatsapp-rust worker, when `whatsapp_backend` selects
    /// it. Mutually exclusive with `whatsapp` (the Go sidecar supervisor).
    wa_native: Option<NativeWhatsAppProvider>,
    /// T-49: the resolved WhatsApp backend (env beats the stored setting).
    wa_backend: WhatsAppBackend,
    instagram: Option<InstagramProvider>,
    messenger: Option<MessengerProvider>,
    slack: Option<SlackProvider>,
    /// Latest QR payload from the WhatsApp sidecar (AuthChanged detail).
    wa_qr: Option<String>,
    /// T-33: the device is linked but the one-time HistorySync was missed.
    /// Derived from local WhatsApp rows; never "Up to date" in this state.
    wa_history_missing: bool,
    /// Deadline after a WhatsApp connect before missing-history is decided.
    wa_history_deadline: Option<Instant>,
    /// A real HistorySync chunk was seen this session.
    wa_saw_history: bool,
    store: Option<Store>,
    /// T-36: the batched store writer (its own thread + connection). Bulk
    /// rows and room records go here; the UI never blocks on it.
    store_writer: Option<StoreWriter>,
    /// T-36: bounded-freshness inbox snapshot, used during bulk sync.
    inbox_cache: Option<InboxCache>,
    /// T-36: earliest time the tray/taskbar total may be recomputed during
    /// bulk sync (coalescing, not per message).
    unread_publish_due: Option<Instant>,
    /// T-47: bounded avatar download queue + disk cache worker pool.
    media: Option<MediaService>,
    avatar_queue: AvatarQueue,
    avatar_paths: BTreeMap<(Platform, RoomId), (String, PathBuf)>,
    avatar_inflight: BTreeMap<MediaKey, AvatarOwner>,
    wa_avatar_queried: BTreeSet<RoomId>,
    /// T-36 FIX: writer jobs held while the queue is full. Retried FIFO at
    /// the top of each frame: nothing is dropped, the UI never blocks.
    pending_jobs: VecDeque<PendingJob>,
    /// T-36 FIX (round 3): provider events pruned out of the bounded channel
    /// buffer (purge path). Poll consumes them before fresh events, counted
    /// against the frame budget; other platforms' events are never dropped.
    deferred_events: VecDeque<ProviderEvent>,
    /// Last persistence failure, rendered as a visible notice.
    store_error: Option<String>,
    /// Last auth failure text from the provider, shown in the auth panel.
    auth_error: Option<String>,
    /// Non-error auth progress (e.g. "Opening your browser…").
    slack_auth_detail: Option<String>,
    active: Platform,
    selected: Option<(Platform, RoomId)>,
    /// Sidebar filter: `None` is the unified "All chats" inbox.
    filter: Option<Platform>,
    /// Global search box and the page it last loaded.
    search: TextEdit,
    search_query: String,
    search_hits: Vec<UnifiedMessage>,
    search_offset: u32,
    search_done: bool,
    search_error: Option<String>,
    /// When the debounced live search should run.
    search_due: Option<Instant>,
    /// Muted rooms are silent; the tray can flip this while the window is away.
    muted: bool,
    /// Pinned rooms sort to the top of the inbox. Empty outside the demo seed.
    pinned_rooms: BTreeSet<(Platform, RoomId)>,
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
    /// First unread message captured when the room was opened, for the
    /// "New messages" divider. The badge itself is cleared by `RoomOpened`.
    first_unread: Option<MessageId>,
    /// In-chat search box, toggled from the conversation header.
    chat_search: TextEdit,
    chat_search_open: bool,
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
    /// T-33: on-demand history throttle. Per-room last request and a rolling
    /// minute of request timestamps.
    history_fetch_requested: BTreeMap<(Platform, RoomId), i64>,
    history_fetch_window: Vec<i64>,
    /// Rooms whose SQLite history is exhausted; provider fallback may run.
    history_exhausted: BTreeSet<(Platform, RoomId)>,
    /// Oldest id already requested from the provider, so an unchanged top does
    /// not request the same page again.
    history_fetch_cursor: BTreeMap<(Platform, RoomId), MessageId>,
    /// T-29: per-room composer drafts. Kept across room switches in memory and
    /// persisted to `drafts.json` on quit (settings-free local state).
    drafts: Drafts,
    /// T-29: pending sends, bounded by `PENDING_SEND_CAP`. Cleared on
    /// ack/failure/timeout/disconnect; the cap fails the oldest marker.
    pending_sends: VecDeque<PendingSend>,
    /// T-29: client-side sequence for local send ids (`local-<n>`).
    send_seq: u64,
    /// T-29: the message the composer is replying to (quote bar above it).
    reply_to: Option<ReplyTarget>,
    /// T-29: a file picked for attachment, shown as a chip until sent.
    attachment: Option<PendingAttachment>,
    /// T-29: the emoji picker panel is open.
    emoji_open: bool,
    /// T-29: a file is hovering over the composer (drop highlight).
    drop_hover: bool,
    /// T-29: a transient composer notice ("not supported on X", "too large").
    composer_notice: Option<String>,
    /// T-29: the inbound typing indicator, cleared when it expires.
    typing: Option<TypingState>,
    /// T-29: wall-clock ms of the last outbound typing signal (throttle).
    typing_last: Option<i64>,
    /// T-29: the message whose row is hovered; its Reply control shows.
    hovered: Option<MessageId>,
    /// T-29 review: launch nonce for local send ids (`local-<nonce>-<n>`), so
    /// ids stay unique across restarts.
    launch_nonce: i64,
    /// T-29 review: bounded echo-before-ack buffer.
    echo_holds: EchoHolds,
    /// T-29 review round 2: bounded index of otid -> invented ack id, waiting
    /// for the echo that carries the REAL server id.
    otid_index: VecDeque<(MessageId, MessageId)>,
}

impl std::fmt::Debug for Ui {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ui")
            .field("active", &self.active)
            .field("selected", &self.selected)
            .field("muted", &self.muted)
            .field("unread", &self.app.total_unread(now_ms()))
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

/// T-29: the quit path: the live composer text becomes its room's draft, and
/// the whole book is written atomically to `drafts.json`.
fn flush_drafts(s: &mut Ui, _tx: &mut Tx) {
    if let Some((platform, room_id)) = s.selected.clone() {
        s.drafts
            .set(platform, &room_id, s.composer.text.trim_end());
    }
    let path = s.data_dir.join("drafts.json");
    if let Err(error) = s.drafts.save(&path) {
        eprintln!("chatmux: drafts save failed: {error}");
    }
}

/// T-36: quit hook — flush the batched writer before the process ends, so no
/// accepted job is lost (store_flush_on_shutdown). Rune's fast exit does not
/// drop state, so the flush cannot live in `Drop` alone. Held jobs are drained
/// into the writer first: `push_all` blocks for capacity while the worker
/// keeps committing, so the wait is bounded by the drain.
fn shutdown_writer(s: &mut Ui, _tx: &mut Tx) {
    let held: Vec<StoreJob> = s
        .pending_jobs
        .drain(..)
        .map(PendingJob::into_store_job)
        .collect();
    if let Some(writer) = s.store_writer.as_ref() {
        writer.push_all(held);
    }
    if let Some(writer) = s.store_writer.take() {
        drop(writer);
    }
}

/// T-29 + T-36: the single quit hook — the draft book is written first, then
/// the batched writer flushes with held jobs drained: nothing accepted is
/// lost at quit.
fn quit_flush(s: &mut Ui, _tx: &mut Tx) {
    flush_drafts(s, _tx);
    shutdown_writer(s, _tx);
}

/// Runs the real app on this machine's window server.
///
/// Closing the window keeps the process alive and hides to the tray; Quit from
/// the tray (or the menu) ends the loop, which drops the supervisors so the
/// sidecar's job object kills it (BLUEPRINT 8C).
pub fn run() {
    let app = rune::App::new(app_spec())
        .keep_running()
        // T-29 + T-36: quitting writes the composer's draft book, then
        // flushes the batched writer with held jobs drained.
        .on_quit(quit_flush)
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
                        let total = s.app.total_unread(now_ms());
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

/// T-34: sign-in and unread states for the headless screenshots. Debug-only
/// demo data; release builds fall back to an empty main view.
///
/// T-29 adds the composer states: a multiline draft, the reply-to preview,
/// the Sending/Failed+Retry send rows, and an attachment chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapScreen {
    Main,
    Welcome,
    Settings,
    IgSignIn,
    IgError,
    IgTwoFactor,
    MsgSignIn,
    LargeUnread,
    ComposerDraft,
    ComposerReply,
    SendStates,
    Attachment,
}

pub fn headless_spec_for_snap(snap: SnapScreen) -> AppSpec<Ui> {
    match snap {
        SnapScreen::Main | SnapScreen::Welcome | SnapScreen::Settings => {
            let screen = match snap {
                SnapScreen::Welcome => Screen::Welcome,
                SnapScreen::Settings => Screen::Settings,
                _ => Screen::Main,
            };
            headless_spec_for(screen)
        }
        other => AppSpec::new("ChatMux", (1280.0, 800.0), snap_init(other), view),
    }
}

fn snap_init(snap: SnapScreen) -> fn() -> Ui {
    match snap {
        SnapScreen::IgSignIn => headless_ig_init,
        SnapScreen::IgError => headless_ig_error_init,
        SnapScreen::IgTwoFactor => headless_ig_2fa_init,
        SnapScreen::MsgSignIn => headless_msg_init,
        SnapScreen::LargeUnread => headless_large_unread_init,
        SnapScreen::ComposerDraft => headless_composer_draft_init,
        SnapScreen::ComposerReply => headless_composer_reply_init,
        SnapScreen::Attachment => headless_attachment_init,
        _ => headless_init,
    }
}

fn headless_ig_init() -> Ui {
    headless_snap_init(SnapScreen::IgSignIn)
}

fn headless_ig_error_init() -> Ui {
    headless_snap_init(SnapScreen::IgError)
}

fn headless_ig_2fa_init() -> Ui {
    headless_snap_init(SnapScreen::IgTwoFactor)
}

fn headless_msg_init() -> Ui {
    headless_snap_init(SnapScreen::MsgSignIn)
}

fn headless_large_unread_init() -> Ui {
    headless_snap_init(SnapScreen::LargeUnread)
}

/// T-29: a multiline draft in the composer, auto-grown past one line.
fn headless_composer_draft_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Main;
    ui.composer.text = String::from(
        "Shipping plan for the release:\n1. Windows installer signed today\n2. macOS notarisation tomorrow\n3. Release notes by Friday - ping me if the checklist moves.",
    );
    ui.composer.set_caret(0);
    ui
}

/// T-29: the reply-to preview above the composer.
fn headless_composer_reply_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Main;
    ui.reply_to = Some(ReplyTarget {
        message_id: MessageId::new("demo-tg-team-3"),
        label: String::from("Mara"),
        preview: String::from("Reminder: the release checklist is in the pinned message."),
    });
    ui.composer.text = String::from("On it - walking through the native sync prototype now.");
    ui.composer.set_caret(0);
    ui
}

/// T-29: an attachment chip waiting above the composer.
fn headless_attachment_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Main;
    ui.attachment = Some(PendingAttachment {
        path: PathBuf::from("reports/q4-release-checklist.pdf"),
        name: String::from("q4-release-checklist.pdf"),
        size: 1_234_567,
    });
    ui.composer.text = String::from("Attaching the signed checklist:");
    ui.composer.set_caret(0);
    ui
}

fn headless_snap_init(snap: SnapScreen) -> Ui {
    let mut ui = headless_init();
    #[cfg(debug_assertions)]
    {
        ui.screen = Screen::Main;
        match snap {
            SnapScreen::IgSignIn => set_meta_snap(
                &mut ui,
                Platform::Instagram,
                AuthState::WaitingForUsername,
                None,
            ),
            SnapScreen::IgError => {
                set_meta_snap(
                    &mut ui,
                    Platform::Instagram,
                    AuthState::Error,
                    Some("wrong_password"),
                );
                ui.auth_user.text = String::from("ada@example.com");
            }
            SnapScreen::IgTwoFactor => set_meta_snap(
                &mut ui,
                Platform::Instagram,
                AuthState::WaitingForCode,
                Some("challenge:totp"),
            ),
            SnapScreen::MsgSignIn => set_meta_snap(
                &mut ui,
                Platform::Messenger,
                AuthState::WaitingForUsername,
                None,
            ),
            SnapScreen::LargeUnread => {
                let room_id = RoomId::new("tg-news");
                ui.app.reduce(ProviderEvent::RoomUpserted {
                    room: Room {
                        id: room_id.clone(),
                        platform: Platform::Telegram,
                        name: String::from("Daily News"),
                    },
                });
                ui.app.reduce(ProviderEvent::DialogUpserted {
                    platform: Platform::Telegram,
                    room_id,
                    unread: 121_891,
                    pinned: false,
                    archived: false,
                    mute_until: None,
                    peer_kind: chat_core::PeerKind::Channel,
                    last_preview: Some(String::from("Today's headlines")),
                    last_timestamp: Some(now_ms()),
                });
                ui.active = Platform::Telegram;
                ui.filter = None;
            }
            SnapScreen::Main | SnapScreen::Welcome | SnapScreen::Settings => {}
            // The composer snaps build their own state above.
            _ => {}
        }
    }
    let _ = snap;
    ui
}

#[cfg(debug_assertions)]
fn set_meta_snap(ui: &mut Ui, platform: Platform, state: AuthState, detail: Option<&str>) {
    ui.active = platform;
    ui.selected = None;
    ui.filter = Some(platform);
    ui.auth_detail = detail.map(str::to_owned);
    ui.app.reduce(ProviderEvent::AuthChanged {
        platform,
        state,
        detail: detail.map(str::to_owned),
        flow_id: None,
    });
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
    let mut app = seed_state();
    // Screenshots open the richest room, not whichever id sorts first.
    let selected = app
        .rooms()
        .find(|room| room.platform == Platform::Telegram && room.id.as_str() == "tg-team")
        .or_else(|| app.rooms().find(|room| room.platform == Platform::Telegram))
        .map(|room| (room.platform, room.id.clone()));
    let mut first_unread = None;
    if let Some((platform, room_id)) = selected.as_ref() {
        // The open room is read, exactly like a click does. Keep the first
        // unread id so the conversation can draw its "New messages" divider.
        let unread = app.unread_count(*platform, room_id);
        if unread > 0 {
            first_unread = app
                .room(*platform, room_id)
                .and_then(|state| first_unread_message(state, unread));
        }
        app.reduce(AppAction::RoomOpened {
            platform: *platform,
            room_id: room_id.clone(),
        });
    }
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
        auth_reveal_password: false,
        auth_field_error: None,
        auth_focus_state: None,
        auth_context: None,
        auth_detail: None,
        meta_cooldown: BTreeMap::new(),
        events,
        events_tx,
        telegram: None,
        whatsapp: None,
        wa_native: None,
        wa_backend: WhatsAppBackend::Sidecar,
        instagram: None,
        messenger: None,
        slack: None,
        wa_qr: None,
        wa_history_missing: false,
        wa_history_deadline: None,
        wa_saw_history: false,
        store: None,
        store_writer: None,
        inbox_cache: None,
        unread_publish_due: None,
        media: None,
        avatar_queue: AvatarQueue::new(),
        avatar_paths: BTreeMap::new(),
        avatar_inflight: BTreeMap::new(),
        wa_avatar_queried: BTreeSet::new(),
        pending_jobs: VecDeque::new(),
        deferred_events: VecDeque::new(),
        store_error: None,
        auth_error: None,
        slack_auth_detail: None,
        active: Platform::Telegram,
        selected,
        filter: None,
        search: TextEdit::new(""),
        search_query: String::new(),
        search_hits: Vec::new(),
        search_offset: 0,
        search_done: true,
        search_error: None,
        search_due: None,
        muted: false,
        pinned_rooms: demo_pinned_rooms(),
        live_since: BTreeMap::new(),
        window: None,
        tray: None,
        last_unread: 0,
        highlight: None,
        first_unread,
        chat_search: TextEdit::new(""),
        chat_search_open: false,
        history_wanted: None,
        history_next_wanted: None,
        history_older_in_flight: BTreeSet::new(),
        history_newer_in_flight: BTreeSet::new(),
        history_fetch_deadline: BTreeMap::new(),
        history_fetch_requested: BTreeMap::new(),
        history_fetch_window: Vec::new(),
        history_exhausted: BTreeSet::new(),
        history_fetch_cursor: BTreeMap::new(),
        drafts: Drafts::default(),
        pending_sends: VecDeque::new(),
        send_seq: 0,
        reply_to: None,
        attachment: None,
        emoji_open: false,
        drop_hover: false,
        composer_notice: None,
        typing: None,
        typing_last: None,
        hovered: None,
        launch_nonce: now_ms(),
        echo_holds: EchoHolds::default(),
        otid_index: VecDeque::new(),
    }
}

fn setup(_s: &mut Ui, waker: Waker) {
    let _ = WAKER.set(waker);
}

/// Drains provider events and applies them through the single reducer. Runs
/// between frames, never inside `view`.
fn poll(s: &mut Ui, _now: f64, tx: &mut Tx) -> bool {
    sync_auth_context(s);
    let mut changed = false;
    // T-36: writer failures stay visible.
    if let Some(writer) = s.store_writer.as_mut() {
        for error in writer.drain_errors() {
            s.store_error = Some(error);
        }
    }
    // T-33: a linked WhatsApp device whose one-time history was missed cannot
    // become "Up to date" by reconnecting. Decide once per connect from local
    // rows, then show the Re-link action instead.
    if let Some(due) = s.wa_history_deadline {
        if Instant::now() >= due {
            s.wa_history_deadline = None;
            let rows = s
                .store
                .as_ref()
                .and_then(|store| store.count_messages(Platform::WhatsApp).ok())
                .unwrap_or(0);
            let missing = whatsapp_history_missing(
                s.app.auth_state(Platform::WhatsApp) == AuthState::Connected,
                s.wa_saw_history,
                rows,
            );
            if missing != s.wa_history_missing {
                s.wa_history_missing = missing;
                changed = true;
            }
        } else {
            changed = true;
        }
    }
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
    // T-29: a send with no ack within SEND_TIMEOUT fails its row; an already
    // settled row is never moved (law `send_timeout_settled_untouched`).
    if !s.pending_sends.is_empty() {
        let mut kept: VecDeque<PendingSend> = VecDeque::with_capacity(s.pending_sends.len());
        let mut expired_sends: Vec<PendingSend> = Vec::new();
        for pending in s.pending_sends.drain(..) {
            if pending.deadline <= deadline {
                expired_sends.push(pending);
            } else {
                kept.push_back(pending);
            }
        }
        s.pending_sends = kept;
        for pending in expired_sends {
            let current = s
                .app
                .room(pending.platform, &pending.room)
                .and_then(|state| state.status_of(&pending.local_id))
                .unwrap_or(MessageStatus::Sending);
            let next = send_timeout_settle(current);
            fail_send_row(s, pending.platform, &pending.room, &pending.local_id, next);
            changed = true;
        }
    }
    // T-29 review: an echoed own message whose send timed out is released as
    // a normal message (the ack never came to merge it).
    if !s.echo_holds.is_empty() {
        for expired in s.echo_holds.expire(now_ms()) {
            insert_delivered_message(s, &expired);
            changed = true;
        }
    }
    // Live search: run once the debounce elapses, never inside `view`.
    if let Some(due) = s.search_due {
        if Instant::now() >= due {
            s.search_due = None;
            run_search(s);
            changed = true;
        } else {
            // Keep frames coming until the deadline is reached.
            changed = true;
        }
    }
    // T-36: a frame applies at most UI_FRAME_EVENT_BUDGET events within
    // UI_FRAME_BUDGET; the rest waits for the next frame, none dropped.
    let frame_started = Instant::now();
    let mut applied = 0usize;
    while frame_may_take(applied, frame_started.elapsed()) {
        // T-36 FIX: held writer jobs retry first (FIFO). Messages re-enter
        // the normal flow (queued below); room/status/purge jobs retry
        // directly. A full queue ends the frame (the provider reader blocks
        // on the bounded events channel); a gone worker settles the job
        // synchronously. The UI never blocks.
        let mut event: Option<ProviderEvent> = None;
        let mut frame_done = false;
        if let Some(job) = s.pending_jobs.pop_front() {
            match job {
                PendingJob::Message(message) => {
                    event = Some(ProviderEvent::MessageReceived { message });
                }
                PendingJob::Room(record) => {
                    match queue_job(s, || StoreJob::Room(record.clone())) {
                        JobPlaced::Queued => {}
                        JobPlaced::Held => {
                            s.pending_jobs.push_front(PendingJob::Room(record));
                            frame_done = true;
                        }
                        JobPlaced::SyncNow => {
                            if let Some(store) = s.store.as_ref()
                                && let Err(error) = store.upsert_room(&record)
                            {
                                let text = format!("store room write failed: {error}");
                                eprintln!("chatmux: {text}");
                                s.store_error = Some(text);
                            }
                        }
                    }
                }
                PendingJob::Contact {
                    platform,
                    owner,
                    full_name,
                    push_name,
                } => {
                    match queue_job(s, || StoreJob::Contact {
                        platform,
                        owner: owner.clone(),
                        full_name: full_name.clone(),
                        push_name: push_name.clone(),
                    }) {
                        JobPlaced::Queued => {}
                        JobPlaced::Held => {
                            s.pending_jobs.push_front(PendingJob::Contact {
                                platform,
                                owner,
                                full_name,
                                push_name,
                            });
                            frame_done = true;
                        }
                        JobPlaced::SyncNow => {
                            if let Some(store) = s.store.as_ref()
                                && let Err(error) = store.upsert_contact(
                                    platform,
                                    &owner,
                                    full_name.as_deref(),
                                    push_name.as_deref(),
                                )
                            {
                                let text = format!("store contact write failed: {error}");
                                eprintln!("chatmux: {text}");
                                s.store_error = Some(text);
                            }
                        }
                    }
                }
                PendingJob::Avatar {
                    platform,
                    owner,
                    avatar,
                } => {
                    match queue_job(s, || StoreJob::Avatar {
                        platform,
                        owner: owner.clone(),
                        avatar: avatar.clone(),
                    }) {
                        JobPlaced::Queued => {}
                        JobPlaced::Held => {
                            s.pending_jobs.push_front(PendingJob::Avatar {
                                platform,
                                owner,
                                avatar,
                            });
                            frame_done = true;
                        }
                        JobPlaced::SyncNow => {
                            if let Some(store) = s.store.as_ref()
                                && let Err(error) =
                                    store.upsert_avatar(platform, &owner, avatar.as_ref())
                            {
                                let text = format!("store avatar write failed: {error}");
                                eprintln!("chatmux: {text}");
                                s.store_error = Some(text);
                            }
                        }
                    }
                }
                PendingJob::Status(platform, room_id, message_id, status) => {
                    match queue_job(s, || StoreJob::Status {
                        platform,
                        room_id: room_id.clone(),
                        message_id: message_id.clone(),
                        status,
                    }) {
                        JobPlaced::Queued => {}
                        JobPlaced::Held => {
                            s.pending_jobs.push_front(PendingJob::Status(
                                platform,
                                room_id,
                                message_id,
                                status,
                            ));
                            frame_done = true;
                        }
                        JobPlaced::SyncNow => {
                            if let Some(store) = s.store.as_ref()
                                && let Err(error) = store
                                    .advance_status(platform, &room_id, &message_id, status)
                            {
                                let text = format!("store status update failed: {error}");
                                eprintln!("chatmux: {text}");
                                s.store_error = Some(text);
                            }
                        }
                    }
                }
                PendingJob::Purge(platform) => {
                    match queue_job(s, || StoreJob::Purge(platform)) {
                        JobPlaced::Queued => {}
                        JobPlaced::Held => {
                            s.pending_jobs.push_front(PendingJob::Purge(platform));
                            frame_done = true;
                        }
                        JobPlaced::SyncNow => {
                            if let Some(store) = s.store.as_ref()
                                && let Err(error) = store.purge_platform(platform)
                            {
                                let text = format!("store purge failed: {error}");
                                eprintln!("chatmux: {text}");
                                s.store_error = Some(text);
                            }
                        }
                    }
                }
            }
        } else {
            // T-36 FIX (round 3): the deferred deque (pruned channel events)
            // drains before fresh events; both count against the budget.
            match s.deferred_events.pop_front().or_else(|| s.events.try_recv().ok()) {
                Some(received) => event = Some(received),
                None => frame_done = true,
            }
        }
        if frame_done {
            break;
        }
        let Some(mut event) = event else {
            // A settled non-message job: keep the frame going.
            continue;
        };
        // Every event counts against the frame's event cap.
        applied = applied.saturating_add(1);
        // T-29: a status event for a request id routes to its local row, and
        // the failure clears the pending marker.
        if let ProviderEvent::MessageStatusUpdated { message_id, .. } = &event
            && let Some(index) = s
                .pending_sends
                .iter()
                .position(|pending| pending.req_id == *message_id)
            && let Some(pending) = s.pending_sends.remove(index)
            && let ProviderEvent::MessageStatusUpdated {
                message_id: routed, ..
            } = &mut event
        {
            *routed = pending.local_id;
        }
        // T-29: the provider acknowledged one of our sends: route by req id
        // to the local row and replace its id with the server id in one
        // reducer step (law `send_ack_replaces_local_id`).
        if let ProviderEvent::SendAck {
            platform,
            room_id,
            req_id,
            message,
            otid,
        } = &event
        {
            let known = s
                .pending_sends
                .iter()
                .position(|pending| pending.req_id == *req_id);
            if let Some(index) = known
                && let Some(pending) = s.pending_sends.remove(index)
            {
                // T-29 review round 2: when the echo was already held under
                // its otid, the ack replaces the local row with the echo's
                // REAL server id; otherwise the invented ack row stands and
                // the otid is indexed so the echo can replace it later.
                let held_real = otid.as_ref().and_then(|otid| s.echo_holds.take_otid(otid));
                let replacement = held_real.as_ref().unwrap_or(message);
                if let Some(store) = s.store.as_ref()
                    && let Err(error) =
                        store.acknowledge(*platform, room_id, &pending.local_id, replacement)
                {
                    let text = format!("store ack failed: {error}");
                    eprintln!("chatmux: {text}");
                    s.store_error = Some(text);
                }
                s.app.reduce(AppAction::SendAck {
                    platform: *platform,
                    room_id: room_id.clone(),
                    local_id: pending.local_id,
                    message: replacement.clone(),
                });
                if held_real.is_none() && let Some(otid) = otid.as_ref() {
                    push_otid(s, otid.clone(), message.id().clone());
                }
                // T-29 review: the paste temp file dies with its ack.
                if let MessageContent::File { path: Some(path), .. } = replacement.content() {
                    drop_paste_file(&s.data_dir, Path::new(path));
                }
            } else {
                // Unknown req id (restart, late ack): a plain delivery.
                let mut inserted = false;
                if let Some(store) = s.store.as_ref() {
                    match store.upsert_message(message) {
                        Ok(is_new) => inserted = is_new,
                        Err(error) => {
                            let text = format!("store upsert failed: {error}");
                            eprintln!("chatmux: {text}");
                            s.store_error = Some(text);
                        }
                    }
                }
                s.app.reduce(AppAction::MessageArrived {
                    message: message.clone(),
                    is_new_row: inserted,
                });
            }
            changed = true;
            // The ack row is the server row: its buffered echo (if any) is
            // dropped, never inserted beside it.
            s.echo_holds.drop_ack(message.id(), otid.as_ref());
            continue;
        }
        // T-29 review: an own-message echo while the room has in-flight sends
        // is held (bounded) until its SendAck arrives or the send times out,
        // so it never inserts a second row next to the local one. Matched by
        // server id only, never by content or room order.
        if let ProviderEvent::MessageReceived { message } = &event {
            // T-29 review round 2: an echo whose otid matches a recorded ack
            // replaces the invented row with its REAL server id (one row).
            if message.otid().is_some() {
                let position = s
                    .otid_index
                    .iter()
                    .position(|(recorded, _)| echo_matches_otid(message.otid(), Some(recorded)));
                if let Some(index) = position
                    && let Some((_, meta_id)) = s.otid_index.remove(index)
                {
                    if let Some(store) = s.store.as_ref()
                        && let Err(error) = store.acknowledge(
                            message.platform(),
                            message.room_id(),
                            &meta_id,
                            message,
                        )
                    {
                        let text = format!("store ack failed: {error}");
                        eprintln!("chatmux: {text}");
                        s.store_error = Some(text);
                    }
                    s.app.reduce(AppAction::SendAck {
                        platform: message.platform(),
                        room_id: message.room_id().clone(),
                        local_id: meta_id,
                        message: message.clone(),
                    });
                    changed = true;
                    continue;
                }
            }
            let in_flight = s.pending_sends.iter().any(|pending| {
                pending.platform == message.platform()
                    && pending.room.as_str() == message.room_id().as_str()
            });
            let timeout_ms = i64::try_from(SEND_TIMEOUT.as_millis()).unwrap_or(i64::MAX);
            let (decision, evicted) =
                s.echo_holds.observe(message, in_flight, now_ms(), timeout_ms);
            if let Some(evicted) = evicted {
                insert_delivered_message(s, &evicted);
            }
            if decision != EchoDecision::Insert {
                changed = true;
                continue;
            }
        }
        // T-36 FIX: every message goes to the batched writer — the UI thread
        // never writes SQLite. Newness is decided by the reducer (the RAM
        // window and its eviction watermark answer "was this row new"). A
        // full queue holds the event (bounded overflow buffer, retried next
        // frame); a gone worker or a full buffer settles it synchronously.
        let mut hold = false;
        if let ProviderEvent::MessageReceived { message } = &event
            && s.store.is_some()
        {
            match queue_job(s, || StoreJob::Message(message.clone())) {
                JobPlaced::Queued => {}
                JobPlaced::Held => {
                    s.pending_jobs.push_back(PendingJob::Message(message.clone()));
                    hold = true;
                }
                JobPlaced::SyncNow => {
                    if let Some(store) = s.store.as_ref()
                        && let Err(error) = store.upsert_message(message)
                    {
                        let text = format!("store upsert failed: {error}");
                        eprintln!("chatmux: {text}");
                        s.store_error = Some(text);
                    }
                }
            }
        }
        if hold {
            break;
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
        // T-33: a sidecar notice (e.g. logout did not reach WhatsApp) is shown
        // as a visible banner.
        if let ProviderEvent::Notice { text, .. } = &event {
            s.store_error = Some(text.clone());
        }
        // A status event for a row outside the RAM window still advances it in
        // SQLite: a writer job, ordered behind the message jobs on the same
        // queue. A full queue holds it; a gone worker settles it synchronously.
        if let ProviderEvent::MessageStatusUpdated {
            platform,
            room_id,
            message_id,
            status,
        } = &event
        {
            let (platform, room_id, message_id, status) =
                (*platform, room_id.clone(), message_id.clone(), *status);
            match queue_job(s, || StoreJob::Status {
                platform,
                room_id: room_id.clone(),
                message_id: message_id.clone(),
                status,
            }) {
                JobPlaced::Queued => {}
                JobPlaced::Held => {
                    s.pending_jobs
                        .push_back(PendingJob::Status(platform, room_id, message_id, status));
                }
                JobPlaced::SyncNow => {
                    if let Some(store) = s.store.as_ref()
                        && let Err(error) =
                            store.advance_status(platform, &room_id, &message_id, status)
                    {
                        let text = format!("store status update failed: {error}");
                        eprintln!("chatmux: {text}");
                        s.store_error = Some(text);
                    }
                }
            }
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
            if *platform == Platform::WhatsApp {
                s.wa_history_deadline = Some(Instant::now() + Duration::from_secs(12));
                s.wa_saw_history = false;
            }
        }
        // A real HistorySync chunk clears the missed-history state.
        if let ProviderEvent::SyncProgress {
            platform: Platform::WhatsApp,
            phase: chat_core::SyncPhase::Syncing,
            ..
        } = &event
        {
            s.wa_saw_history = true;
            s.wa_history_missing = false;
            s.wa_history_deadline = None;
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
            // The password, code and cookie text never stay in UI state.
            clear_auth_secrets(s);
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
        // T-29: the inbound typing indicator. A typing event sets it for the
        // room; a cancel clears it. `poll` re-arms a wake so the header
        // refreshes and the expiry clears it.
        if let ProviderEvent::Typing {
            platform,
            room_id,
            is_typing,
            name,
        } = &event
        {
            if *is_typing {
                s.typing = Some(TypingState {
                    platform: *platform,
                    room: room_id.clone(),
                    name: name.clone(),
                    until: now_ms().saturating_add(TYPING_VISIBLE_MS),
                });
            } else if s
                .typing
                .as_ref()
                .is_some_and(|typing| typing.platform == *platform && typing.room == *room_id)
            {
                s.typing = None;
            }
        }
        // T-29: disconnect, sign-out and a crash fail every pending send of
        // that platform; no marker may leak.
        if let ProviderEvent::AuthChanged {
            platform,
            state,
            ..
        } = &event
            && *state != AuthState::Connected
        {
            fail_platform_pending(s, *platform);
        }
        if let ProviderEvent::SidecarCrashed { platform } = &event {
            fail_platform_pending(s, *platform);
        }
        // T-36: rooms persist through the same batched writer: every
        // room-upsert, dialog-upsert and contact-name update writes the rooms
        // table. A full queue falls back to a synchronous write.
        let room_key = match &event {
            ProviderEvent::RoomUpserted { room } => Some((room.platform, room.id.clone())),
            ProviderEvent::DialogUpserted { platform, room_id, .. } => {
                Some((*platform, room_id.clone()))
            }
            ProviderEvent::DialogMuted { platform, room_id, .. } => {
                Some((*platform, room_id.clone()))
            }
            ProviderEvent::ContactUpserted { platform, room_id, .. } => {
                Some((*platform, room_id.clone()))
            }
            ProviderEvent::AvatarUpserted {
                platform, owner, ..
            } => Some((*platform, owner.clone())),
            _ => None,
        };
        let contact_job = match &event {
            ProviderEvent::ContactUpserted {
                platform,
                room_id,
                full_name,
                push_name,
            } => Some((
                *platform,
                room_id.clone(),
                full_name.clone(),
                push_name.clone(),
            )),
            _ => None,
        };
        let avatar_job = match &event {
            ProviderEvent::AvatarUpserted {
                platform,
                owner,
                avatar,
            } => Some((*platform, owner.clone(), avatar.clone())),
            _ => None,
        };
        // `reduce` reports whether this message was a first delivery. A
        // redelivery/upsert therefore cannot toast again
        // (notify_once_per_message). History rows take the history path
        // (is_new_row=false): they enter the window for previews but never
        // count as new, so a large import leaves unread and pending_new
        // untouched.
        let is_new = if let ProviderEvent::MessageReceived { message } = &event
            && history_row
        {
            s.app.reduce(AppAction::MessageArrived {
                message: message.clone(),
                is_new_row: false,
            })
        } else {
            s.app.reduce(event)
        };
        if own_jump {
            // Own send while scrolled up: reload the newest page so it shows.
            jump_to_latest(s);
        }
        if let Some((platform, room_id)) = room_key
            && let Some(record) = room_record(&s.app, platform, &room_id)
        {
            match queue_job(s, || StoreJob::Room(record.clone())) {
                JobPlaced::Queued => {}
                JobPlaced::Held => s.pending_jobs.push_back(PendingJob::Room(record)),
                JobPlaced::SyncNow => {
                    if let Some(store) = s.store.as_ref()
                        && let Err(error) = store.upsert_room(&record)
                    {
                        let text = format!("store room write failed: {error}");
                        eprintln!("chatmux: {text}");
                        s.store_error = Some(text);
                    }
                }
            }
        }
        if let Some((platform, owner, full_name, push_name)) = contact_job {
            match queue_job(s, || StoreJob::Contact {
                platform,
                owner: owner.clone(),
                full_name: full_name.clone(),
                push_name: push_name.clone(),
            }) {
                JobPlaced::Queued => {}
                JobPlaced::Held => s.pending_jobs.push_back(PendingJob::Contact {
                    platform,
                    owner,
                    full_name,
                    push_name,
                }),
                JobPlaced::SyncNow => {
                    if let Some(store) = s.store.as_ref()
                        && let Err(error) = store.upsert_contact(
                            platform,
                            &owner,
                            full_name.as_deref(),
                            push_name.as_deref(),
                        )
                    {
                        let text = format!("store contact write failed: {error}");
                        eprintln!("chatmux: {text}");
                        s.store_error = Some(text);
                    }
                }
            }
        }
        if let Some((platform, owner, avatar)) = avatar_job {
            if avatar.is_none() {
                s.avatar_paths.remove(&(platform, owner.clone()));
            }
            match queue_job(s, || StoreJob::Avatar {
                platform,
                owner: owner.clone(),
                avatar: avatar.clone(),
            }) {
                JobPlaced::Queued => {}
                JobPlaced::Held => s.pending_jobs.push_back(PendingJob::Avatar {
                    platform,
                    owner,
                    avatar,
                }),
                JobPlaced::SyncNow => {
                    if let Some(store) = s.store.as_ref()
                        && let Err(error) = store.upsert_avatar(platform, &owner, avatar.as_ref())
                    {
                        let text = format!("store avatar write failed: {error}");
                        eprintln!("chatmux: {text}");
                        s.store_error = Some(text);
                    }
                }
            }
        }
        if let Some((active, live, message)) = incoming
            && notify_on_new_row(
                notifications_allowed(
                    s.settings.notifications,
                    notify_decision(
                        message.is_from_me(),
                        active,
                        s.muted
                            || s.app
                                .room(message.platform(), message.room_id())
                                .is_some_and(|room| room.is_muted(now_ms())),
                        live,
                        is_new,
                    ),
                ),
                is_new,
            )
        {
            eligible.push(message);
        }
        changed = true;
    }
    if !s.events.is_empty() || !s.deferred_events.is_empty() || !s.pending_jobs.is_empty() {
        // More work than one frame's budget: ask for the next frame so
        // painting and input keep happening during imports. 1 ms paces a
        // held frame (the writer commits within ~15 ms) instead of spinning.
        tx.wake_after(Duration::from_millis(1));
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
    focus_auth_input(s, tx);
    arm_mute_expiry_tick(s, tx);
    // T-29: clear an expired typing indicator and keep one frame armed until
    // it does (same wake pattern as the mute expiry).
    if let Some(typing) = &s.typing {
        if typing.until <= now_ms() {
            s.typing = None;
            changed = true;
        } else {
            let delta = typing.until.saturating_sub(now_ms()).clamp(1_000, 60_000);
            tx.wake_after(Duration::from_millis(u64::try_from(delta).unwrap_or(60_000)));
        }
    }
    // T-36: during bulk sync the tray/taskbar total and the room list are
    // recomputed a few times per second, not per message; outside sync both
    // stay as fresh as before.
    let syncing = ALL_PLATFORMS.iter().any(|platform| {
        s.app
            .sync_state(*platform)
            .is_some_and(|state| state.phase() == SyncPhase::Syncing)
    });
    if syncing {
        if s.unread_publish_due.is_none_or(|due| Instant::now() >= due) {
            publish_unread(s);
            s.unread_publish_due = Some(Instant::now() + UNREAD_PUBLISH_INTERVAL);
        }
        if s
            .inbox_cache
            .as_ref()
            .is_none_or(|cache| Instant::now() >= cache.due)
        {
            s.inbox_cache = Some(InboxCache {
                filter: s.filter,
                due: Instant::now() + UNREAD_PUBLISH_INTERVAL,
                entries: inbox_entries(s),
            });
        }
    } else {
        publish_unread(s);
        s.unread_publish_due = None;
        s.inbox_cache = None;
    }
    changed = drain_media_events(s) || changed;
    tick_avatars(s);
    changed
}

fn drain_media_events(s: &mut Ui) -> bool {
    let Some(media) = s.media.as_mut() else {
        return false;
    };
    let mut changed = false;
    while let Some(event) = media.try_recv() {
        match event {
            MediaEvent::Ready { key, path } => {
                if let Some(owner) = s.avatar_inflight.remove(&key)
                    && settle_ready_avatar(
                        &s.app,
                        &mut s.avatar_queue,
                        &mut s.avatar_paths,
                        owner,
                        path,
                    )
                {
                    changed = true;
                }
            }
            MediaEvent::Failed { key, .. } | MediaEvent::Cancelled { key } => {
                if let Some(owner) = s.avatar_inflight.remove(&key)
                    && s.app
                        .avatar(owner.platform, &owner.room)
                        .is_some_and(|current| current.version == owner.version)
                {
                    s.avatar_queue.mark_failed(&owner);
                    changed = true;
                }
            }
            MediaEvent::Progress { .. } => {}
        }
    }
    changed
}

/// Applies a completed `MediaEvent::Ready` only if `app` still holds the same
/// avatar version for `owner` (preventing deleted or superseded in-flight
/// downloads from resurrecting stale entries).
pub fn settle_ready_avatar(
    app: &AppState,
    queue: &mut AvatarQueue,
    paths: &mut BTreeMap<(Platform, RoomId), (String, PathBuf)>,
    owner: AvatarOwner,
    path: PathBuf,
) -> bool {
    let is_current = app
        .avatar(owner.platform, &owner.room)
        .is_some_and(|current| current.version == owner.version);
    if !is_current {
        return false;
    }
    queue.confirm(&owner);
    paths.insert((owner.platform, owner.room), (owner.version, path));
    true
}

/// Collects all visible room avatars and the open room's recent sender avatars
/// without pre-truncating at `AVATAR_TICK_BUDGET`, so `AvatarQueue::tick` skips
/// already-confirmed owners and still fetches unconfirmed sender avatars.
pub fn visible_avatar_owners(
    app: &AppState,
    rooms: &[(Platform, RoomId)],
    selected: Option<&(Platform, RoomId)>,
) -> Vec<AvatarOwner> {
    let mut owners: Vec<AvatarOwner> = Vec::with_capacity(rooms.len());
    let mut seen: BTreeSet<(Platform, RoomId)> = BTreeSet::new();
    let push_owner = |platform: Platform,
                      room_id: &RoomId,
                      owners: &mut Vec<AvatarOwner>,
                      seen: &mut BTreeSet<(Platform, RoomId)>| {
        let key = (platform, room_id.clone());
        if !seen.insert(key) {
            return;
        }
        if let Some(avatar) = app.avatar(platform, room_id) {
            owners.push(AvatarOwner {
                platform,
                room: room_id.clone(),
                version: avatar.version.clone(),
            });
        }
    };
    for (platform, room_id) in rooms {
        push_owner(*platform, room_id, &mut owners, &mut seen);
    }
    if let Some((platform, room_id)) = selected
        && let Some(room_state) = app.room(*platform, room_id)
    {
        let messages: Vec<_> = room_state.messages().collect();
        for message in messages.into_iter().rev().take(30) {
            if let Some(sender_id) = message.sender_id() {
                push_owner(*platform, sender_id, &mut owners, &mut seen);
            }
        }
    }
    owners
}

fn collect_visible_avatar_owners(s: &Ui) -> Vec<AvatarOwner> {
    let entries = s
        .inbox_cache
        .as_ref()
        .map_or_else(|| inbox_entries(s), |cache| cache.entries.clone());
    let rooms: Vec<(Platform, RoomId)> = entries
        .iter()
        .map(|entry| (entry.room.platform, entry.room.id.clone()))
        .collect();
    visible_avatar_owners(&s.app, &rooms, s.selected.as_ref())
}

fn tick_avatars(s: &mut Ui) {
    if s.app.auth_state(Platform::WhatsApp) == AuthState::Connected {
        let mut to_query: Vec<RoomId> = Vec::new();
        let entries = s
            .inbox_cache
            .as_ref()
            .map_or_else(|| inbox_entries(s), |cache| cache.entries.clone());
        for entry in &entries {
            if to_query.len() >= AVATAR_TICK_BUDGET {
                break;
            }
            if entry.room.platform == Platform::WhatsApp
                && s.app.avatar(Platform::WhatsApp, &entry.room.id).is_none()
                && !s.wa_avatar_queried.contains(&entry.room.id)
                && !to_query.contains(&entry.room.id)
            {
                to_query.push(entry.room.id.clone());
            }
        }
        if let Some((Platform::WhatsApp, room_id)) = s.selected.as_ref()
            && let Some(room_state) = s.app.room(Platform::WhatsApp, room_id)
        {
            let messages: Vec<_> = room_state.messages().collect();
            for message in messages.into_iter().rev().take(30) {
                if to_query.len() >= AVATAR_TICK_BUDGET {
                    break;
                }
                if let Some(sender_id) = message.sender_id()
                    && s.app.avatar(Platform::WhatsApp, sender_id).is_none()
                    && !s.wa_avatar_queried.contains(sender_id)
                    && !to_query.contains(sender_id)
                {
                    to_query.push(sender_id.clone());
                }
            }
        }
        for owner in to_query.into_iter().take(AVATAR_TICK_BUDGET) {
            if s.wa_avatar_queried.len() >= 2048 {
                s.wa_avatar_queried.clear();
            }
            s.wa_avatar_queried.insert(owner.clone());
            if let Some(wa) = s.wa_native.as_ref() {
                let _ = wa.fetch_avatar(owner);
            } else if let Some(wa) = s.whatsapp.as_ref() {
                let _ = wa.fetch_avatar(owner);
            }
        }
    }
    let visible = collect_visible_avatar_owners(s);
    if visible.is_empty() {
        return;
    }
    let to_fetch = s.avatar_queue.tick(&visible);
    let Some(media) = s.media.as_ref() else {
        return;
    };
    for owner in to_fetch {
        let Some(avatar) = s.app.avatar(owner.platform, &owner.room) else {
            continue;
        };
        let media_ref = avatar.media_ref();
        match media.request(&media_ref, MediaVariant::Avatar) {
            Ok(key) => {
                s.avatar_inflight.insert(key, owner);
            }
            Err(_) => {
                s.avatar_queue.mark_failed(&owner);
            }
        }
    }
}

/// T-34: a mute end must refresh the tray total even when nothing else emits.
/// Ask Rune for one wake at the earliest expiry, clamped to 1 s..1 h so a huge
/// or slightly-past timestamp can neither spin nor sleep forever. Every poll
/// re-arms, so the next active mute is picked up after this one fires.
fn arm_mute_expiry_tick(s: &Ui, tx: &mut Tx) {
    let now = now_ms();
    if let Some(until) = s.app.next_mute_expiry(now) {
        let delta = until.saturating_sub(now).clamp(1_000, 3_600_000);
        tx.wake_after(Duration::from_millis(
            u64::try_from(delta).unwrap_or(3_600_000),
        ));
    }
}

/// T-34: pure mirror of the `auth_secret_cleared_on_switch` law. A changed
/// sign-in context clears the shared secret fields; an unchanged one keeps the
/// draft (and its reveal state).
///
/// LAW: auth_secret_cleared_on_switch
/// LAW: auth_secret_kept_on_same
fn auth_secret_cleared(old: AuthContext, new: AuthContext) -> bool {
    old != new
}

/// Zeroize both text models and drop the reveal state. Called on every sign-in
/// context change and after every submit.
fn clear_auth_secrets(s: &mut Ui) {
    s.auth_input.text.zeroize();
    s.auth_input.set_caret(0);
    s.auth_user.text.zeroize();
    s.auth_user.set_caret(0);
    s.auth_reveal_password = false;
    s.auth_field_error = None;
}

fn sync_auth_context(s: &mut Ui) {
    let current: AuthContext = (
        s.active,
        s.filter,
        s.screen,
        s.app.auth_state(s.active),
    );
    let cleared = s
        .auth_context
        .is_none_or(|old| auth_secret_cleared(old, current));
    if cleared {
        clear_auth_secrets(s);
    }
    s.auth_context = Some(current);
}

/// T-34: put focus on the first field of a sign-in form once per state, so the
/// user can type without clicking.
fn focus_auth_input(s: &mut Ui, tx: &mut Tx) {
    let platform = s.active;
    if !matches!(
        platform,
        Platform::Instagram | Platform::Messenger | Platform::Telegram
    ) {
        return;
    }
    let state = s.app.auth_state(platform);
    if s.auth_focus_state == Some((platform, state)) {
        return;
    }
    s.auth_focus_state = Some((platform, state));
    let key = match platform {
        Platform::Telegram => {
            if state == AuthState::Connected {
                None
            } else {
                Some(String::from("auth-input"))
            }
        }
        _ => match state {
            AuthState::Connected | AuthState::WaitingForQr | AuthState::Submitting => None,
            AuthState::WaitingForCode => Some(format!("{}-code-input", platform.as_str())),
            AuthState::WaitingForCookies => Some(format!("{}-cookie-input", platform.as_str())),
            _ => Some(format!("{}-user-input", platform.as_str())),
        },
    };
    if let Some(key) = key {
        tx.focus_when_shown(key, false);
    }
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
    let total = s.app.total_unread(now_ms());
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
        MessageContent::File { name, .. } => format!("[file {name}]"),
        MessageContent::Sticker { .. } => String::from("[sticker]"),
        MessageContent::Voice { .. } => String::from("[voice message]"),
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
    let (telegram, auth_error) = spawn_telegram(event_tx.clone());
    let slack = spawn_slack(event_tx.clone());
    // No demo seed in the real app, debug or release: a platform that is not
    // signed in shows its sign-in state. The demo dataset lives in `demo` and
    // is reachable only through the headless smoke/screenshot path.
    let app = AppState::default();
    let data_dir = app_data_dir();
    let sidecar_dir = sidecar_data_dir();
    let settings_path = data_dir.join("settings.json");
    let mut settings = Settings::load(&settings_path);
    // T-29: the draft book is settings-free local state, loaded before the
    // UI exists and written back on quit.
    let drafts = Drafts::load(&data_dir.join("drafts.json"));
    let (store, store_error) = match open_store(&data_dir) {
        Ok(store) => {
            purge_demo_rows(&store, &mut settings, &settings_path);
            (Some(store), None)
        }
        Err(error) => {
            eprintln!("chatmux: {error}");
            (None, Some(error))
        }
    };
    // T-29 review: a crash leaves Sending rows and paste temp files behind.
    // The launch sweep settles every unacked Sending row once; the paste
    // sweep clears last session's temp files.
    let mut store_error = store_error;
    if let Some(store) = store.as_ref()
        && let Err(error) = store.fail_restored_sending()
    {
        let text = format!("store restore sweep failed: {error}");
        eprintln!("chatmux: {text}");
        store_error = Some(text);
    }
    // T-29 review round 2: paste temp files survive the sweep only while a
    // persisted row references them (a Failed row kept for Retry).
    let referenced: BTreeSet<String> = store
        .as_ref()
        .and_then(|store| store.stored_file_paths().ok())
        .map_or_else(BTreeSet::new, |paths| paths.into_iter().collect());
    sweep_pastes(&data_dir, &referenced);
    // T-36: the batched store writer owns its own connection; the UI keeps
    // the reader (WAL allows concurrent reads). A spawn failure degrades to
    // the synchronous write path — never a lost message.
    let store_path = data_dir.join("chatmux.sqlite");
    let store_writer = store.as_ref().and_then(|_| match open_writer(&store_path) {
        Ok(conn) => match StoreWriter::spawn(conn) {
            Ok(writer) => Some(writer),
            Err(error) => {
                eprintln!("chatmux: store writer unavailable: {error}");
                None
            }
        },
        Err(error) => {
            eprintln!("chatmux: store writer unavailable: {error}");
            None
        }
    });

    // T-49: env beats the stored setting; an unknown value never switches.
    let wa_backend = whatsapp_backend_selection(
        std::env::var("CHATMUX_WHATSAPP_BACKEND").ok().as_deref(),
        settings.whatsapp_backend,
    );

    let media_settings = MediaSettings::load(&data_dir.join("media.json"));
    let media_cap = media_settings.cache_limit_bytes().max(64 * 1024 * 1024);
    let mut fetchers: BTreeMap<Platform, Arc<dyn MediaFetcher>> = BTreeMap::new();
    if let Some(tg) = telegram.as_ref() {
        fetchers.insert(Platform::Telegram, tg.fetcher());
    }
    if let Some(sl) = slack.as_ref() {
        fetchers.insert(Platform::Slack, sl.fetcher());
    }
    let url_fetcher: Arc<dyn MediaFetcher> = Arc::new(AvatarUrlFetcher);
    fetchers.insert(Platform::WhatsApp, Arc::clone(&url_fetcher));
    fetchers.insert(Platform::Instagram, Arc::clone(&url_fetcher));
    fetchers.insert(Platform::Messenger, url_fetcher);
    let media = match DiskCache::new(data_dir.join("media"), media_cap)
        .and_then(|cache| MediaService::spawn(cache, fetchers, 2))
    {
        Ok(service) => Some(service),
        Err(error) => {
            eprintln!("chatmux: media service unavailable: {error}");
            None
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
        auth_reveal_password: false,
        auth_field_error: None,
        auth_focus_state: None,
        auth_context: None,
        auth_detail: None,
        meta_cooldown: BTreeMap::new(),
        events: event_rx,
        events_tx: event_tx,
        telegram,
        whatsapp: None,
        wa_native: None,
        wa_backend,
        instagram: None,
        messenger: None,
        slack,
        wa_qr: None,
        wa_history_missing: false,
        wa_history_deadline: None,
        wa_saw_history: false,
        store,
        store_writer,
        inbox_cache: None,
        unread_publish_due: None,
        media,
        avatar_queue: AvatarQueue::new(),
        avatar_paths: BTreeMap::new(),
        avatar_inflight: BTreeMap::new(),
        wa_avatar_queried: BTreeSet::new(),
        pending_jobs: VecDeque::new(),
        deferred_events: VecDeque::new(),
        store_error,
        auth_error,
        slack_auth_detail: None,
        active: Platform::Telegram,
        selected: None,
        filter: None,
        search: TextEdit::new(""),
        search_query: String::new(),
        search_hits: Vec::new(),
        search_offset: 0,
        search_done: true,
        search_error: None,
        search_due: None,
        muted: false,
        pinned_rooms: BTreeSet::new(),
        live_since: BTreeMap::new(),
        window: None,
        tray: None,
        last_unread: 0,
        highlight: None,
        first_unread: None,
        chat_search: TextEdit::new(""),
        chat_search_open: false,
        history_wanted: None,
        history_next_wanted: None,
        history_older_in_flight: BTreeSet::new(),
        history_newer_in_flight: BTreeSet::new(),
        history_fetch_deadline: BTreeMap::new(),
        history_fetch_requested: BTreeMap::new(),
        history_fetch_window: Vec::new(),
        history_exhausted: BTreeSet::new(),
        history_fetch_cursor: BTreeMap::new(),
        drafts,
        pending_sends: VecDeque::new(),
        send_seq: 0,
        reply_to: None,
        attachment: None,
        emoji_open: false,
        drop_hover: false,
        composer_notice: None,
        typing: None,
        typing_last: None,
        hovered: None,
        launch_nonce: now_ms(),
        echo_holds: EchoHolds::default(),
        otid_index: VecDeque::new(),
    };
    // Everything already on disk or in a provider backlog predates this launch.
    let started = now_ms();
    for platform in ALL_PLATFORMS {
        ui.live_since.insert(platform, started);
    }
    // T-36: rooms come back from disk before any provider connects. A legacy
    // database (messages but no rooms) is backfilled once from its messages,
    // so the user's existing chats reappear without re-linking.
    if let Some(store) = ui.store.as_ref() {
        match store.backfill_rooms().and_then(|_| store.load_rooms()) {
            Ok(rooms) => {
                ui.app.reduce(AppAction::RoomsRestored { rooms });
            }
            Err(error) => {
                let text = format!("room restore failed: {error}");
                eprintln!("chatmux: {text}");
                ui.store_error = Some(text);
            }
        }
        match store.load_contacts() {
            Ok(contacts) => {
                ui.app.reduce(AppAction::ContactsRestored { contacts });
            }
            Err(error) => {
                let text = format!("contact restore failed: {error}");
                eprintln!("chatmux: {text}");
                ui.store_error = Some(text);
            }
        }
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
    if !fetch_history_settles(false, outcome) {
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
    s: &mut Ui,
    platform: Platform,
    room_id: &RoomId,
    before: Option<MessageId>,
) -> bool {
    // T-33: on-demand history asks the user's phone, so throttle it: one
    // request per room per 5 s and at most 20 per rolling minute. A throttled
    // request sends nothing, so the caller never marks it in flight.
    if platform == Platform::WhatsApp {
        let now = now_ms();
        let key = (platform, room_id.clone());
        let last = s.history_fetch_requested.get(&key).copied().unwrap_or(0);
        s.history_fetch_window
            .retain(|requested| now.saturating_sub(*requested) < 60_000);
        let recent = u32::try_from(s.history_fetch_window.len()).unwrap_or(u32::MAX);
        if fetch_history_throttled(last, now, 5_000, recent, 20) {
            return false;
        }
        s.history_fetch_requested.insert(key, now);
        s.history_fetch_window.push(now);
    }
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
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => s.wa_native.as_ref().is_some_and(|provider| {
                provider
                    .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                    .is_ok()
            }),
            WhatsAppBackend::Sidecar => s.whatsapp.as_ref().is_some_and(|provider| {
                provider
                    .fetch_history(room_id.clone(), before, HISTORY_PAGE)
                    .is_ok()
            }),
        },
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

/// Opens a room. Every mutation goes through the reducer; the provider hears
/// about it only over its own bounded channel.
fn open_room(s: &mut Ui, platform: Platform, room_id: RoomId) {
    if platform == Platform::WhatsApp {
        ensure_whatsapp(s);
        // T-49: the native worker marks the opened chat read on the server
        // (whole-chat read; the local badge is already cleared by RoomOpened).
        if s.wa_backend == WhatsAppBackend::Native
            && let Some(provider) = s.wa_native.as_ref()
        {
            let _ = provider.mark_read(room_id.clone());
        }
    }
    if platform == Platform::Instagram {
        ensure_instagram(s);
    }
    if platform == Platform::Messenger {
        ensure_messenger(s);
    }
    s.active = platform;
    s.selected = Some((platform, room_id.clone()));
    // T-29: the composer belongs to the room being opened: its draft is
    // restored (law `draft_survives_switch`), and the reply, attachment,
    // notice, emoji panel and typing state are per-room too.
    s.composer.text = s
        .drafts
        .get(platform, &room_id)
        .unwrap_or_default()
        .to_owned();
    s.composer.set_caret(0);
    s.reply_to = None;
    s.attachment = None;
    s.composer_notice = None;
    s.emoji_open = false;
    s.typing = None;
    s.typing_last = None;
    s.hovered = None;
    // Capture the first unread id before RoomOpened resets the badge.
    let unread = s.app.unread_count(platform, &room_id);
    s.first_unread = if unread > 0 {
        s.app
            .room(platform, &room_id)
            .and_then(|state| first_unread_message(state, unread))
    } else {
        None
    };
    s.chat_search = TextEdit::new("");
    s.chat_search_open = false;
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
    }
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
    let fetcher = TelegramFetcherHandle::new();
    let provider = TelegramProvider::with_fetcher(command_tx, fetcher.clone());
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
            if let Err(error) =
                provider_telegram::run_with_fetcher(config, events, command_rx, wake, Some(fetcher))
                    .await
            {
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
    let fetcher = SlackFetcherHandle::new();
    let provider = SlackProvider::with_fetcher(command_tx, fetcher.clone());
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
            if let Err(error) =
                provider_slack::run_with_fetcher(app, events, command_rx, wake, fetcher).await
            {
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

/// T-26: a release build deletes the demo seed's cached rows once, so an
/// install that ever ran a demo build cannot show fake chats. The
/// `demo_purged` flag records success, so later starts skip the work; debug
/// builds keep their data so the smoke screenshots stay reproducible.
fn purge_demo_rows(store: &Store, settings: &mut Settings, settings_path: &Path) {
    if !seed_purge_needed(settings.demo_purged, cfg!(debug_assertions)) {
        return;
    }
    match store.purge_demo_rows() {
        Ok(removed) => {
            settings.demo_purged = true;
            if let Err(error) = settings.save(settings_path) {
                // Not fatal: the purge is idempotent, so the next start retries.
                eprintln!("chatmux: could not record demo cleanup: {error}");
            }
            if removed > 0 {
                eprintln!("chatmux: removed {removed} demo rows");
            }
        }
        Err(error) => eprintln!("chatmux: demo row cleanup failed: {error}"),
    }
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
// Demo seed: debug-only dataset for headless screenshots (see `demo.rs`)
// ---------------------------------------------------------------------------

/// The state the headless smoke and screenshots render. Release builds get an
/// empty state, because the demo dataset is compiled out (T-26).
fn seed_state() -> AppState {
    #[cfg(debug_assertions)]
    {
        demo::seed_state(now_ms())
    }
    #[cfg(not(debug_assertions))]
    {
        AppState::default()
    }
}

/// Pinned demo rooms are a screenshot detail; production has none.
fn demo_pinned_rooms() -> BTreeSet<(Platform, RoomId)> {
    #[cfg(debug_assertions)]
    {
        demo::pinned_rooms()
    }
    #[cfg(not(debug_assertions))]
    {
        BTreeSet::new()
    }
}

fn first_room(app: &AppState, platform: Platform) -> Option<(Platform, RoomId)> {
    app.rooms()
        .find(|room| room.platform == platform)
        .map(|room| (room.platform, room.id.clone()))
}

/// The first message that was unread at open time: `unread` messages back from
/// the end of the current window.
fn first_unread_message(state: &chat_core::RoomState, unread: u32) -> Option<MessageId> {
    let messages: Vec<&UnifiedMessage> = state.messages().collect();
    let offset = messages.len().saturating_sub(unread as usize);
    messages.get(offset).map(|message| message.id().clone())
}

// ---------------------------------------------------------------------------
// Render: immutable borrow only
// ---------------------------------------------------------------------------

fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let t = tok::theme(cx.system_dark());
    match s.screen {
        Screen::Main => main_view(s, cx, t),
        Screen::Welcome => welcome_view(s, t),
        Screen::Settings => settings_view(s, t),
    }
}

fn main_view(s: &Ui, cx: &mut Cx<Ui>, t: Theme) -> El {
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
            .child(chat_area(s, cx, t)),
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
            ))
            .child(data_path_row(
                "settings-open-logs-folder",
                "Logs (sidecar + provider/sync events)",
                &s.sidecar_dir.join("logs"),
                t,
                open_logs_folder,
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
            match s.wa_backend {
                WhatsAppBackend::Native => {
                    // Dropping the handle closes the command channel: the
                    // worker sees `commands.recv()` return None and shuts
                    // down cleanly.
                    s.wa_native = None;
                }
                WhatsAppBackend::Sidecar => {
                    if let Some(provider) = s.whatsapp.take() {
                        provider.stop();
                    }
                }
            }
            let dir = sidecar_data_dir();
            for name in ["whatsapp.db", "whatsapp.db-wal", "whatsapp.db-shm"] {
                remove_file(&dir.join(name));
            }
            for name in [
                "wa-native.sqlite",
                "wa-native.sqlite-wal",
                "wa-native.sqlite-shm",
            ] {
                remove_file(&s.data_dir.join(name));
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

/// One press restores a platform whose sync or auth reported an error. Each
/// provider is restarted through its own path; nothing is faked.
fn retry_platform(s: &mut Ui, platform: Platform) {
    s.auth_error = None;
    s.slack_auth_detail = None;
    match platform {
        Platform::Telegram => {
            // Dropping the handle closes the command channel: `run` sees
            // `commands.recv()` return None, breaks its loop and disconnects,
            // so a repeated Retry can never leave a second worker behind.
            s.telegram = None;
            let (telegram, error) = spawn_telegram(s.events_tx.clone());
            s.telegram = telegram;
            s.auth_error = error;
        }
        Platform::WhatsApp => {
            match s.wa_backend {
                WhatsAppBackend::Native => s.wa_native = None,
                WhatsAppBackend::Sidecar => {
                    if let Some(provider) = s.whatsapp.take() {
                        provider.stop();
                    }
                }
            }
            ensure_whatsapp(s);
        }
        Platform::Instagram => {
            if let Some(provider) = s.instagram.take() {
                provider.stop();
            }
            ensure_instagram(s);
        }
        Platform::Messenger => {
            if let Some(provider) = s.messenger.take() {
                provider.stop();
            }
            ensure_messenger(s);
        }
        Platform::Slack => sign_in_slack(s),
    }
}

fn retry_button(platform: Platform, t: Theme) -> El {
    row()
        .key("chat-retry")
        .role("button")
        .label("Retry")
        .h(30.0)
        .px(12.0)
        .center()
        .radius(radius::MD)
        .fill(t.card)
        .hover(t.hover)
        .on_press(move |s: &mut Ui| retry_platform(s, platform))
        .child(text("Retry").font(type_::LABEL).color(t.text))
}

/// T-33: one press logs the WhatsApp device out cleanly, deletes the local
/// session and shows a fresh QR. WhatsApp only sends history right after
/// linking, so this is the only way to import it after a missed sync.
fn relink_whatsapp(s: &mut Ui) {
    let had_device = s.app.auth_state(Platform::WhatsApp) == AuthState::Connected;
    let had_handle = match s.wa_backend {
        WhatsAppBackend::Native => s.wa_native.is_some(),
        WhatsAppBackend::Sidecar => s.whatsapp.is_some(),
    };
    if had_handle {
        match s.wa_backend {
            WhatsAppBackend::Native => {
                if let Some(provider) = s.wa_native.as_ref() {
                    let _ = provider.logout();
                }
            }
            WhatsAppBackend::Sidecar => {
                if let Some(provider) = s.whatsapp.as_ref() {
                    let _ = provider.relink();
                }
            }
        }
    } else {
        ensure_whatsapp(s);
    }
    // The local session is always cleared; a network logout failure arrives
    // later as a Notice from the sidecar. `logout_ok` is unknown at request
    // time, so the immediate plan assumes success.
    if relink_clears_local(had_device, true) {
        s.wa_history_missing = false;
        s.wa_history_deadline = None;
        s.wa_saw_history = false;
        s.wa_qr = None;
        s.active = Platform::WhatsApp;
        s.selected = None;
    }
    if relink_notifies_removal(true) {
        s.store_error = Some(String::from(
            "Couldn't sign out this device from WhatsApp. On your phone open Linked devices and remove ChatMux.",
        ));
    }
    s.app.reduce(ProviderEvent::AuthChanged {
        platform: Platform::WhatsApp,
        state: relink_next_auth(had_device, true),
        detail: None,
        flow_id: None,
    });
}

fn relink_button(t: Theme) -> El {
    row()
        .key("wa-relink")
        .role("button")
        .label("Re-link to import history")
        .h(20.0)
        .px(6.0)
        .center()
        .radius(radius::MD)
        .fill(tok::accent(1, true).alpha(0.25))
        .on_press(relink_whatsapp)
        .child(
            text("Re-link")
                .font(TextStyle::new(9.5, 600.0))
                .color(t.text),
        )
}

fn any_connected(app: &AppState) -> bool {
    ALL_PLATFORMS
        .iter()
        .any(|platform| app.auth_state(*platform) == AuthState::Connected)
}

/// Settings > Remove data: purge that platform's SQLite rows (transaction, FTS
/// included), sign it out, then clear its rooms/messages/unread in the model.
fn remove_platform_data(s: &mut Ui, platform: Platform) {
    // T-36 FIX (round 2): purge end to end — drop this platform's held jobs
    // and buffered provider events first, so nothing re-inserts rows after
    // the purge job (store_purge_after_queue covers queued, held and
    // buffered work).
    s.pending_jobs
        .retain(|job| held_job_platform(job) != platform);
    prune_buffered_events(s, platform);
    // The purge is a writer job, ordered behind every job queued before it:
    // nothing of that platform survives. A gone worker or a full overflow
    // buffer settles it synchronously.
    match queue_job(s, || StoreJob::Purge(platform)) {
        JobPlaced::Queued => {}
        JobPlaced::Held => s.pending_jobs.push_back(PendingJob::Purge(platform)),
        JobPlaced::SyncNow => {
            if let Some(store) = s.store.as_ref()
                && let Err(error) = store.purge_platform(platform)
            {
                s.store_error = Some(format!("remove data failed: {error}"));
                s.purge_confirm = None;
                return;
            }
        }
    }
    sign_out_platform(s, platform);
    s.app.reduce(AppAction::PlatformPurged { platform });
    s.avatar_paths.retain(|(p, _), _| *p != platform);
    s.avatar_inflight
        .retain(|_, owner| owner.platform != platform);
    if platform == Platform::WhatsApp {
        s.wa_avatar_queried.clear();
    }
    if s.selected.as_ref().is_some_and(|(p, _)| *p == platform) {
        s.selected = None;
    }
    s.purge_confirm = None;
    s.screen = Screen::Settings;
}

/// The platform a held writer job belongs to.
fn held_job_platform(job: &PendingJob) -> Platform {
    match job {
        PendingJob::Message(message) => message.platform(),
        PendingJob::Room(record) => record.platform,
        PendingJob::Contact { platform, .. } => *platform,
        PendingJob::Avatar { platform, .. } => *platform,
        PendingJob::Status(platform, ..) => *platform,
        PendingJob::Purge(platform) => *platform,
    }
}

/// T-36 FIX (round 2): prune one platform's buffered work — held jobs,
/// deferred events and channel events — before the purge job is queued, so
/// nothing re-inserts rows after it.
fn prune_buffered_events(s: &mut Ui, platform: Platform) {
    prune_channel_into(&mut s.deferred_events, &mut s.events, platform, CHANNEL_CAPACITY);
}

/// T-36 FIX (round 3): prune one platform's buffered events without a
/// channel round-trip: move at most `limit` events from the bounded channel
/// into the deferred deque, dropping only the purged platform's. The
/// deferred deque is filtered first (its purged events go too). Other
/// platforms' events are never dropped and order is preserved. Returns how
/// many channel events were moved (purged ones count toward `limit`).
pub fn prune_channel_into(
    deferred: &mut VecDeque<ProviderEvent>,
    channel: &mut mpsc::Receiver<ProviderEvent>,
    platform: Platform,
    limit: usize,
) -> usize {
    deferred.retain(|event| event.platform() != platform);
    let mut moved = 0usize;
    while moved < limit {
        match channel.try_recv() {
            Ok(event) => {
                moved += 1;
                if event.platform() != platform {
                    deferred.push_back(event);
                }
            }
            Err(_) => break,
        }
    }
    moved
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

fn open_logs_folder(s: &mut Ui) {
    let path = s.sidecar_dir.join("logs");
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
        .w(188.0)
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
    sidebar = sidebar.child(all_chats_filter(s, t));
    for platform in ALL_PLATFORMS {
        sidebar = sidebar.child(platform_filter(s, t, platform));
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

/// The unified inbox row. `None` filter means every platform, newest first.
fn all_chats_filter(s: &Ui, t: Theme) -> El {
    let active = s.filter.is_none();
    let unread = s.app.total_unread(now_ms());
    row()
        .key("filter-all")
        .role("button")
        .label("All chats")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .fill(if active { t.hover } else { t.card.alpha(0.0) })
        .hover(t.hover)
        .on_press(|s: &mut Ui| select_filter(s, None))
        .child(
            text("All chats")
                .font(type_::BODY)
                .color(if active { t.text } else { t.text_secondary })
                .grow(1.0),
        )
        .child(unread_badge(unread, t, false, true))
}

/// T-33: full name (absent on the Rust side; delivered as the room name) beats
/// a push name, which beats the JID fallback. Mirrors `app_state_name`.
fn room_title(s: &Ui, room: &Room) -> String {
    s.app.room_title(room)
}

/// T-33: the missed-history state overrides the derived phase, so a linked
/// WhatsApp device with almost no rows never reads "Up to date".
fn displayed_platform_status(s: &Ui, platform: Platform) -> PlatformStatus {
    if platform == Platform::WhatsApp && s.wa_history_missing {
        return PlatformStatus::HistoryMissing;
    }
    let sync = s.app.sync_state(platform);
    platform_status(s.app.auth_state(platform), sync.map(|state| state.phase()))
}

/// One platform filter: name, unread count and the T-26 status line.
fn platform_filter(s: &Ui, t: Theme, platform: Platform) -> El {
    let active = s.filter == Some(platform);
    let sync = s.app.sync_state(platform);
    let status = displayed_platform_status(s, platform);
    let tooltip = status_tooltip(platform, status, sync);
    let unread = platform_unread(&s.app, platform, now_ms());
    col()
        .key(format!("platform-{}", platform.as_str()))
        .w_full()
        .help(tooltip)
        .px(space::S2)
        .py(5.0)
        .gap(1.0)
        .radius(radius::MD)
        .fill(if active { t.hover } else { t.card.alpha(0.0) })
        .hover(t.hover)
        .on_press(move |s: &mut Ui| select_filter(s, Some(platform)))
        .child(
            row()
                .key(format!("platform-name-{}", platform.as_str()))
                .h(20.0)
                .gap(space::S2)
                .center_y()
                .child(
                    el().size(8.0, 8.0)
                        .radius(4.0)
                        .fill(status_color(status, t)),
                )
                .child(
                    text(platform_label(platform))
                        .font(type_::BODY)
                        .color(if active { t.text } else { t.text_secondary })
                        .grow(1.0),
                )
                .child(unread_badge(unread, t, false, true)),
        )
        .child(
            row()
                .key(format!("status-{}", platform.as_str()))
                .px(16.0)
                .gap(space::S2)
                .center_y()
                .child(
                    text(status_text(status, sync))
                        .font(TextStyle::new(9.5, 450.0))
                        .color(status_color(status, t)),
                )
                .child(if platform == Platform::WhatsApp && s.wa_history_missing {
                    relink_button(t)
                } else {
                    el()
                }),
        )
}

fn select_filter(s: &mut Ui, filter: Option<Platform>) {
    s.filter = filter;
    let Some(platform) = filter else {
        return;
    };
    s.screen = Screen::Main;
    s.active = platform;
    match first_room(&s.app, platform) {
        Some((platform, room_id)) => open_room(s, platform, room_id),
        None => s.selected = None,
    }
    match platform {
        Platform::WhatsApp => ensure_whatsapp(s),
        Platform::Instagram => ensure_instagram(s),
        Platform::Messenger => ensure_messenger(s),
        Platform::Telegram | Platform::Slack => {}
    }
}

fn platform_unread(app: &AppState, platform: Platform, now: i64) -> u32 {
    app.platform_unread(platform, now)
}

/// One inbox row, already resolved to everything the row draws.
#[derive(Clone)]
struct InboxEntry {
    room: Room,
    last_ts: i64,
    preview: String,
    unread: u32,
    pinned: bool,
    muted: bool,
}

/// T-36: a bounded-freshness inbox snapshot. During bulk sync the room list
/// is re-sorted at most once per [`UNREAD_PUBLISH_INTERVAL`] instead of per
/// message; the view clones the cached entries and repaints as usual.
struct InboxCache {
    filter: Option<Platform>,
    due: Instant,
    entries: Vec<InboxEntry>,
}

fn inbox_entries(s: &Ui) -> Vec<InboxEntry> {
    let mut entries: Vec<InboxEntry> = s
        .app
        .rooms()
        .filter(|room| s.filter.is_none_or(|platform| room.platform == platform))
        .map(|room| {
            let room_state = s.app.room(room.platform, &room.id);
            let last = room_state.and_then(|state| state.messages().last());
            let (last_ts, preview) = match last {
                Some(message) => (message.timestamp(), room_preview(message)),
                None => (i64::MIN, String::from("No messages yet")),
            };
            InboxEntry {
                room: room.clone(),
                last_ts,
                preview,
                unread: room_state.map_or(0, |state| state.unread_count()),
                // T-36: a room restored as pinned sorts pinned-first too.
                pinned: s.pinned_rooms.contains(&(room.platform, room.id.clone()))
                    || room_state.is_some_and(|state| state.is_pinned()),
                muted: room_state.is_some_and(|state| state.is_muted(now_ms())),
            }
        })
        .collect();
    // LAW: inbox_pinned_first / inbox_newest_first / inbox_platform_tiebreak / inbox_id_tiebreak
    entries.sort_by(|a, b| {
        inbox_cmp(
            a.pinned,
            a.last_ts,
            a.room.platform,
            a.room.id.as_str(),
            b.pinned,
            b.last_ts,
            b.room.platform,
            b.room.id.as_str(),
        )
    });
    entries
}

fn room_list(s: &Ui, t: Theme) -> El {
    // T-36: during bulk sync the sorted list is a bounded-freshness cache;
    // otherwise it is computed exactly as before.
    let entries = s
        .inbox_cache
        .as_ref()
        .filter(|cache| cache.filter == s.filter && Instant::now() < cache.due)
        .map_or_else(|| inbox_entries(s), |cache| cache.entries.clone());
    let title = s.filter.map_or("All chats", platform_label);
    let mut list = col()
        .key("rooms")
        .w(304.0)
        .h_full()
        .fill(t.card.alpha(0.35))
        .child(
            col()
                .key("rooms-title")
                .w_full()
                .px(16.0)
                .py(16.0)
                .gap(2.0)
                .child(text(title).font(type_::TITLE).color(t.text))
                .child(
                    text(format!("{} chats", entries.len()))
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    list = list.child(search_box(s, t));
    let nav: Vec<(Platform, RoomId)> = entries
        .iter()
        .map(|entry| (entry.room.platform, entry.room.id.clone()))
        .collect();
    let body = if !s.search_query.is_empty() {
        search_results(s, t)
    } else if entries.is_empty() {
        empty_chats(s, t)
    } else {
        let now = now_ms();
        let keys: Vec<String> = entries
            .iter()
            .map(|entry| format!("room-{}-{}", entry.room.platform.as_str(), entry.room.id))
            .collect();
        let rows = entries;
        col()
            .key("room-rows")
            .w_full()
            .px(space::S2)
            .py(space::S2)
            .gap(2.0)
            .growth(GrowthSpec::default())
            .virtual_rows(
                rows.len(),
                64.0,
                move |_s: &Ui, i| {
                    keys.get(i)
                        .map_or(Cow::Borrowed("room"), |key| Cow::Owned(key.clone()))
                },
                move |s: &Ui, i| {
                    let Some(entry) = rows.get(i) else {
                        return el();
                    };
                    room_row(s, entry, t, now)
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
    list.focusable(true)
        .on_key(move |s: &mut Ui, key, _tx| room_list_key(s, key, &nav))
}

/// Up/Down move the selection, Enter opens it, Escape clears the search.
fn room_list_key(s: &mut Ui, key: &rune::KeyEvent, nav: &[(Platform, RoomId)]) -> bool {
    match &key.key {
        rune::Key::Escape => clear_search(s),
        rune::Key::Down => {
            move_selection(s, nav, 1);
            true
        }
        rune::Key::Up => {
            move_selection(s, nav, -1);
            true
        }
        rune::Key::Enter => match s.selected.clone() {
            Some((platform, room_id)) => {
                open_room(s, platform, room_id);
                true
            }
            None => false,
        },
        _ => false,
    }
}

fn move_selection(s: &mut Ui, nav: &[(Platform, RoomId)], step: isize) {
    let Some(last) = nav.len().checked_sub(1) else {
        return;
    };
    let current = s.selected.as_ref().and_then(|(platform, id)| {
        nav.iter()
            .position(|(p, r)| p == platform && r.as_str() == id.as_str())
    });
    let next = match current {
        Some(index) => (index as isize + step).clamp(0, last as isize) as usize,
        None if step < 0 => last,
        None => 0,
    };
    if let Some((platform, room_id)) = nav.get(next) {
        s.active = *platform;
        s.selected = Some((*platform, room_id.clone()));
    }
}

fn clear_search(s: &mut Ui) -> bool {
    if s.search_query.is_empty() && s.search.text.is_empty() {
        return false;
    }
    s.search = TextEdit::new("");
    s.search_due = None;
    s.search_query.clear();
    s.search_hits.clear();
    s.search_done = true;
    s.search_error = None;
    true
}

/// Empty inbox for the current filter, with a sign-in action when signed out.
/// Empty inbox for the current filter. It points at the one sign-in surface in
/// the main pane instead of offering a second, differently-behaving button.
fn empty_chats(s: &Ui, t: Theme) -> El {
    let signed_out = match s.filter {
        Some(platform) => s.app.auth_state(platform) != AuthState::Connected,
        None => ALL_PLATFORMS
            .iter()
            .any(|platform| s.app.auth_state(*platform) != AuthState::Connected),
    };
    let mut card = col()
        .key("empty-chats")
        .w_full()
        .px(space::S3)
        .py(24.0)
        .gap(space::S2)
        .child(text("No chats yet").font(type_::TITLE).color(t.text));
    if signed_out {
        let pointer = match s.filter {
            Some(platform) => format!(
                "Sign in to {} from the panel in the main pane.",
                platform_label(platform)
            ),
            None => String::from(
                "Pick a platform on the left, then sign in from its panel in the main pane.",
            ),
        };
        card = card.child(
            text(pointer)
                .font(type_::LABEL)
                .color(t.text_secondary)
                .wrap(),
        );
    }
    card
}

fn search_box(s: &Ui, t: Theme) -> El {
    col()
        .key("search-box")
        .w_full()
        .px(space::S2)
        .pb(space::S2)
        .child(
            row()
                .key("search-shell")
                .w_full()
                .h(34.0)
                .px(space::S2)
                .gap(6.0)
                .center_y()
                .radius(radius::MD)
                .fill(t.bg)
                .border(1.0, t.card_border)
                .child(
                    text("🔍")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(t.text_secondary),
                )
                .child(
                    text_input(&s.search, type_::BODY)
                        .key("search-input")
                        .grow(1.0)
                        .min_w(0.0)
                        .single_line()
                        .placeholder("Search chats", t.text_secondary)
                        .color(t.text)
                        .on_edit(|s: &mut Ui| {
                            // Debounced: `poll` runs the query once typing pauses.
                            s.search_due = Some(Instant::now() + SEARCH_DEBOUNCE);
                            &mut s.search
                        })
                        .on_submit(|s: &mut Ui, _tx| run_search(s)),
                )
                .child(if s.search.text.is_empty() {
                    el()
                } else {
                    row()
                        .key("search-clear")
                        .role("button")
                        .label("Clear search")
                        .size(18.0, 18.0)
                        .center()
                        .radius(9.0)
                        .hover(t.hover)
                        .on_press(|s: &mut Ui| {
                            clear_search(s);
                        })
                        .child(
                            text("✕")
                                .font(TextStyle::new(11.0, 600.0))
                                .color(t.text_secondary),
                        )
                }),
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

fn room_row(s: &Ui, entry: &InboxEntry, t: Theme, now: i64) -> El {
    let room = &entry.room;
    let picked = s.selected.as_ref().is_some_and(|(platform, id)| {
        *platform == room.platform && id.as_str() == room.id.as_str()
    });
    let platform = room.platform;
    let room_id = room.id.clone();
    let name_weight = if entry.unread > 0 { 640.0 } else { 540.0 };
    let preview_color = if entry.unread > 0 {
        t.text
    } else {
        t.text_secondary
    };
    row()
        .key(format!("room-{}-{}", platform.as_str(), room.id))
        .w_full()
        .h(62.0)
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .fill(if picked { t.hover } else { t.card.alpha(0.0) })
        .hover(t.hover)
        .on_press(move |s: &mut Ui| open_room(s, platform, room_id.clone()))
        .child(avatar(&room.name))
        .child(
            col()
                .key("room-copy")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(
                    row()
                        .w_full()
                        .gap(space::S2)
                        .center_y()
                        .child(
                            text(room_title(s, room))
                                .font(TextStyle::new(13.0, name_weight))
                                .color(t.text)
                                .truncate()
                                .grow(1.0),
                        )
                        .child(platform_badge(platform)),
                )
                .child(
                    row()
                        .w_full()
                        .gap(space::S2)
                        .center_y()
                        .child(
                            text(entry.preview.clone())
                                .font(type_::LABEL)
                                .color(preview_color)
                                .truncate()
                                .grow(1.0),
                        )
                        .child(if entry.muted {
                            text("muted")
                                .font(TextStyle::new(9.0, 450.0))
                                .color(t.text_secondary)
                        } else {
                            el()
                        }),
                ),
        )
        .child(
            col()
                .key("room-meta")
                .items_end()
                .gap(3.0)
                .child(
                    text(relative_time(entry.last_ts, now))
                        .font(TextStyle::new(10.5, 450.0))
                        .color(t.text_secondary),
                )
                .child(if entry.unread > 0 {
                    unread_badge(entry.unread, t, entry.muted, false)
                } else if entry.pinned {
                    text("pinned")
                        .font(TextStyle::new(9.0, 500.0))
                        .color(t.text_secondary)
                } else {
                    el()
                }),
        )
}

/// One unread pill. `compact` picks the sidebar/All-chats format (1.2K,
/// 99K+); otherwise it is a per-row count capped at 999+. Muted rows are grey.
fn unread_badge(unread: u32, t: Theme, muted: bool, compact: bool) -> El {
    if unread == 0 {
        return el();
    }
    let label = if compact {
        compact_badge_label(unread)
    } else {
        row_badge_label(unread)
    };
    row()
        .key("unread")
        .h(18.0)
        .px(6.0)
        .center()
        .radius(9.0)
        .fill(if muted {
            t.control_off
        } else {
            tok::accent(0, true)
        })
        .child(
            text(label)
                .font(TextStyle::new(10.0, 600.0))
                .color(if muted {
                    t.text_secondary
                } else {
                    rune::Color::WHITE
                }),
        )
}

/// Initials on a stable colour derived from the name (no image avatar yet).
fn avatar(name: &str) -> El {
    row()
        .size(36.0, 36.0)
        .radius(18.0)
        .center()
        .fill(name_color(name))
        .child(
            text(initials(name))
                .font(TextStyle::new(12.5, 650.0))
                .color(rune::Color::WHITE),
        )
}

fn initials(name: &str) -> String {
    let mut out = String::new();
    for word in name.trim_start_matches('#').split_whitespace() {
        if let Some(ch) = word.chars().next() {
            out.extend(ch.to_uppercase());
            if out.chars().count() >= 2 {
                break;
            }
        }
    }
    if out.is_empty() {
        String::from("?")
    } else {
        out
    }
}

fn name_color(name: &str) -> rune::Color {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    tok::accent((hash % 6) as usize, true)
}

fn platform_short(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "TG",
        Platform::WhatsApp => "WA",
        Platform::Slack => "SL",
        Platform::Instagram => "IG",
        // Messenger's parent brand is Facebook; "MS" read as Microsoft.
        Platform::Messenger => "FB",
    }
}

/// Brand-ish badge colours, dark enough for white text (contrast >= 4.5:1).
fn platform_accent(platform: Platform) -> rune::Color {
    match platform {
        Platform::Telegram => rune::oklch(0.55, 0.13, 245.0),
        Platform::WhatsApp => rune::oklch(0.52, 0.14, 150.0),
        Platform::Slack => rune::oklch(0.50, 0.13, 320.0),
        Platform::Instagram => rune::oklch(0.55, 0.19, 5.0),
        Platform::Messenger => rune::oklch(0.53, 0.17, 275.0),
    }
}

/// A small filled platform tag next to the room name.
fn platform_badge(platform: Platform) -> El {
    let color = platform_accent(platform);
    row()
        .h(15.0)
        .px(4.0)
        .center()
        .radius(7.5)
        .fill(color)
        .child(
            text(platform_short(platform))
                .font(TextStyle::new(8.5, 600.0))
                .color(rune::Color::WHITE),
        )
}

fn room_preview(message: &UnifiedMessage) -> String {
    let body = content_text(message.content());
    if message.is_from_me() {
        format!("You: {body}")
    } else {
        body
    }
}

/// Local wall-clock view of a Unix millisecond timestamp. `None` for the
/// `i64::MIN` sentinel and any value outside `chrono`'s range.
fn local_dt(timestamp: i64) -> Option<DateTime<Local>> {
    Local.timestamp_millis_opt(timestamp).single()
}

/// Days since the Common Era, in the user's local time zone, so `Today` and
/// `Yesterday` flip at local midnight rather than at UTC midnight.
fn local_day(timestamp: i64) -> Option<i64> {
    local_dt(timestamp).map(|dt| i64::from(dt.date_naive().num_days_from_ce()))
}

fn clock_time(timestamp: i64) -> String {
    local_dt(timestamp).map_or_else(String::new, |dt| {
        format!("{:02}:{:02}", dt.hour(), dt.minute())
    })
}

fn weekday_label(weekday: chrono::Weekday) -> &'static str {
    match weekday {
        chrono::Weekday::Mon => "Mon",
        chrono::Weekday::Tue => "Tue",
        chrono::Weekday::Wed => "Wed",
        chrono::Weekday::Thu => "Thu",
        chrono::Weekday::Fri => "Fri",
        chrono::Weekday::Sat => "Sat",
        chrono::Weekday::Sun => "Sun",
    }
}

fn short_date(dt: DateTime<Local>) -> String {
    format!("{:02}.{:02}.{}", dt.day(), dt.month(), dt.year())
}

/// HH:mm today, weekday within the last week, date older. Local time.
fn relative_time(timestamp: i64, now: i64) -> String {
    let Some(dt) = local_dt(timestamp) else {
        return String::new();
    };
    let Some(today) = local_day(now) else {
        return short_date(dt);
    };
    let Some(day) = local_day(timestamp) else {
        return short_date(dt);
    };
    let diff = today.saturating_sub(day);
    if diff == 0 {
        format!("{:02}:{:02}", dt.hour(), dt.minute())
    } else if (1..=6).contains(&diff) {
        weekday_label(dt.weekday()).to_owned()
    } else {
        short_date(dt)
    }
}

/// Label for the date separator above the first message of a local day.
fn day_separator_label(timestamp: i64, now: i64) -> String {
    let Some(dt) = local_dt(timestamp) else {
        return String::new();
    };
    let diff = match (local_day(now), local_day(timestamp)) {
        (Some(today), Some(day)) => today.saturating_sub(day),
        _ => 0,
    };
    match diff {
        0 => String::from("Today"),
        1 => String::from("Yesterday"),
        2..=6 => weekday_label(dt.weekday()).to_owned(),
        _ => short_date(dt),
    }
}

/// Full local date and time for a bubble's hover tooltip.
fn full_date(timestamp: i64) -> String {
    local_dt(timestamp).map_or_else(String::new, |dt| {
        format!(
            "{}, {} {:02}:{:02}",
            weekday_label(dt.weekday()),
            short_date(dt),
            dt.hour(),
            dt.minute()
        )
    })
}

fn toggle_room_mute(s: &mut Ui, key: (Platform, RoomId)) {
    let muted = s
        .app
        .room(key.0, &key.1)
        .is_some_and(|state| state.is_muted(now_ms()));
    s.app.reduce(AppAction::RoomMuted {
        platform: key.0,
        room_id: key.1,
        muted: !muted,
    });
}

fn ensure_whatsapp(s: &mut Ui) {
    if s.wa_backend == WhatsAppBackend::Native {
        ensure_whatsapp_native(s);
        return;
    }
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
            // T-33: seed the chat list from app-state contacts only when the
            // local store is (almost) empty; never flood a full account.
            let seed_contacts = s
                .store
                .as_ref()
                .and_then(|store| store.count_messages(Platform::WhatsApp).ok())
                .is_none_or(|rows| rows < 100);
            let started = if seed_contacts {
                provider.start_seeding_contacts(&data_dir)
            } else {
                provider.start(&data_dir)
            };
            if let Err(error) = started {
                report_whatsapp_error(s, &format!("whatsapp sidecar start: {error}"));
            }
            s.whatsapp = Some(provider);
        }
        Err(error) => report_whatsapp_error(s, &format!("whatsapp sidecar: {error}")),
    }
}

/// T-49: starts the native whatsapp-rust worker. Same shape as
/// [`spawn_telegram`]: a dedicated thread with its own runtime, bounded
/// channels, and owned events upward. A running worker is kept; Retry drops
/// the handle (closing the command channel) and calls this again.
fn ensure_whatsapp_native(s: &mut Ui) {
    if s.wa_native.is_some() {
        return;
    }
    let config = match provider_whatsapp::WhatsAppConfig::load() {
        Ok(config) => config,
        Err(error) => {
            report_whatsapp_error(s, &format!("whatsapp native: {error}"));
            return;
        }
    };
    let (command_tx, command_rx) =
        mpsc::channel::<NativeWhatsAppCommand>(provider_whatsapp::CHANNEL_CAPACITY);
    let provider = NativeWhatsAppProvider::new(command_tx);
    let wake: provider_whatsapp::Wake = Arc::new(|| {
        if let Some(waker) = WAKER.get() {
            waker();
        }
    });
    let report_events = s.events_tx.clone();
    let report_wake = wake.clone();
    let _handle = std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let text = format!("whatsapp native runtime could not start: {error}");
                let _ = report_events.try_send(ProviderEvent::AuthChanged {
                    platform: Platform::WhatsApp,
                    state: AuthState::Error,
                    detail: Some(text),
                    flow_id: None,
                });
                return;
            }
        };
        runtime.block_on(async move {
            if let Err(error) =
                provider_whatsapp::run(config, report_events, command_rx, report_wake).await
            {
                eprintln!("chatmux: whatsapp native provider stopped: {error}");
            }
        });
    });
    s.wa_native = Some(provider);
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
                    .w(460.0)
                    .padding(20.0)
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
        value if value.starts_with("checkpoint") => String::from(
            "Meta needs an extra security check before this account can sign in. Approve it in the official app, or use the cookie fallback below.",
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

fn auth_label(label: &'static str, t: Theme) -> El {
    text(label)
        .font(TextStyle::new(10.5, 550.0))
        .color(t.text_secondary)
}

fn auth_field_error(s: &Ui, field: AuthField) -> El {
    match s.auth_field_error {
        Some((current, message)) if current == field => text(message)
            .font(type_::LABEL)
            .color(tok::accent(2, true))
            .wrap(),
        _ => el(),
    }
}

fn platform_mark(platform: Platform) -> El {
    row()
        .size(34.0, 34.0)
        .radius(17.0)
        .center()
        .fill(platform_accent(platform))
        .child(
            text(platform_short(platform))
                .font(TextStyle::new(11.5, 700.0))
                .color(rune::Color::WHITE),
        )
}

fn spinner(t: Theme) -> El {
    text("◌")
        .font(TextStyle::new(14.0, 600.0))
        .color(t.text_secondary)
        .looping(rune::LoopSpec::rotation(0.9))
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
    let cooldown = s
        .meta_cooldown
        .get(&platform)
        .copied()
        .is_some_and(|until| !provider_sidecar::meta_retry_allowed(now_ms(), until));
    let (title, hint) = match state {
        AuthState::WaitingForUsername => (
            "Sign in with your password",
            "Use the username/email and password for this account. The password is used once, zeroized, and never stored.",
        ),
        AuthState::WaitingForPassword => (
            "Enter your password",
            "The password is used once, zeroized, and never stored.",
        ),
        AuthState::WaitingForCode => (
            "Two-factor verification",
            "Enter the 6-digit code from your authenticator app or SMS.",
        ),
        AuthState::WaitingForCookies => (
            "Import session cookies",
            "Paste a Cookie header, cookies.txt, a JSON export, or a Copy as cURL command.",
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
        .w(460.0)
        .padding(20.0)
        .gap(space::S3)
        .radius(radius::LG)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(
            row()
                .w_full()
                .gap(space::S2)
                .center_y()
                .child(platform_mark(platform))
                .child(
                    text(title.to_owned())
                        .font(type_::TITLE)
                        .color(t.text)
                        .grow(1.0)
                        .min_w(0.0),
                ),
        )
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
                .min_w(0.0)
                .gap(space::S2)
                .padding(10.0)
                .radius(radius::MD)
                .fill(tok::accent(3, true).alpha(0.12))
                .child(
                    text("!")
                        .font(TextStyle::new(11.5, 700.0))
                        .color(tok::accent(3, true)),
                )
                .child(
                    text("Unofficial client: Meta may flag, rate-limit or ban accounts using it. Enable 2FA and use a dedicated account.")
                        .font(type_::LABEL)
                        .color(t.text_secondary)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                ),
        );
    if let Some(detail) = detail {
        let color = if s
            .auth_detail
            .as_deref()
            .is_some_and(|value| value.starts_with("challenge:"))
        {
            t.text_secondary
        } else {
            tok::accent(2, true)
        };
        panel = panel.child(text(detail).font(type_::LABEL).color(color).wrap());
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
            row().gap(space::S2).center_y().child(spinner(t)).child(
                text("Waiting for Meta…")
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            ),
        );
    } else if approve {
        panel = panel.child(
            row().gap(space::S2).center_y().child(spinner(t)).child(
                text("Waiting for approval on your other device…")
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            ),
        );
    } else if code_view {
        panel = panel
            .child(auth_label("Code from authenticator app or SMS", t))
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
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .secure()
                            .label("Verification code")
                            .placeholder("6-digit code", t.text_secondary)
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_input
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(auth_field_error(s, AuthField::Code))
            .child(meta_submit_button(
                platform,
                "Submit code",
                t,
                !s.auth_input.text.trim().is_empty() && !cooldown,
            ));
    } else if cookie_view {
        panel = panel
            .child(
                text("In your browser, copy the cookies.txt export or use Copy as cURL from the Network tab. Files are never read from your browser profile.")
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .wrap(),
            )
            .child(
                text("Required cookies: Instagram sessionid, csrftoken, ds_user_id; Messenger xs, c_user, datr.")
                    .font(type_::LABEL)
                    .color(t.text_secondary)
                    .wrap(),
            )
            .child(auth_label("Cookie header, cookies.txt, JSON or cURL", t))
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
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .secure()
                            .label("Cookie header, cookies.txt, JSON or cURL")
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_input
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(auth_field_error(s, AuthField::Cookies))
            .child(meta_submit_button(
                platform,
                "Use cookies",
                t,
                !s.auth_input.text.trim().is_empty() && !cooldown,
            ))
            .child(meta_toggle_button("Use password instead", t));
    } else if state != AuthState::Connected {
        let username = !s.auth_user.text.trim().is_empty();
        let password = !s.auth_input.text.trim().is_empty();
        panel = panel
            .child(auth_label("Username, email or phone", t))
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
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .label("Username, email or phone")
                            .placeholder("Username, email or phone", t.text_secondary)
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_user
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    ),
            )
            .child(auth_field_error(s, AuthField::Username))
            .child(auth_label("Password", t))
            .child(
                row()
                    .key(format!("{}-password-shell", platform.as_str()))
                    .w_full()
                    .h(38.0)
                    .px(space::S3)
                    .gap(space::S2)
                    .center_y()
                    .radius(radius::MD)
                    .fill(t.bg)
                    .border(1.0, t.card_border)
                    .child(
                        text_input(&s.auth_input, type_::BODY)
                            .key(format!("{}-password-input", platform.as_str()))
                            .w_full()
                            .grow(1.0)
                            .min_w(0.0)
                            .single_line()
                            .secure()
                            .revealed(s.auth_reveal_password)
                            .label("Password")
                            .placeholder("Password", t.text_secondary)
                            .color(t.text)
                            .on_edit(|s: &mut Ui| {
                                s.auth_field_error = None;
                                &mut s.auth_input
                            })
                            .on_submit(|s: &mut Ui, _tx| submit_auth(s)),
                    )
                    .child(
                        row()
                            .key(format!("{}-password-reveal", platform.as_str()))
                            .role("button")
                            .label(if s.auth_reveal_password {
                                "Hide password"
                            } else {
                                "Show password"
                            })
                            .h(24.0)
                            .px(8.0)
                            .center()
                            .radius(radius::MD)
                            .hover(t.hover)
                            .on_press(|s: &mut Ui| s.auth_reveal_password = !s.auth_reveal_password)
                            .child(
                                text(if s.auth_reveal_password {
                                    "Hide"
                                } else {
                                    "Show"
                                })
                                .font(TextStyle::new(10.0, 600.0))
                                .color(t.text_secondary),
                            ),
                    ),
            )
            .child(auth_field_error(s, AuthField::Password))
            .child(meta_submit_button(
                platform,
                "Sign in",
                t,
                username && password && provider_sidecar::meta_start_allowed(state) && !cooldown,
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
            clear_auth_secrets(s);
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
    let submitting = state == AuthState::Submitting;
    let can_submit = !submitting
        && !matches!(
            state,
            AuthState::Connected
                | AuthState::WaitingForQr
                | AuthState::WaitingForUsername
                | AuthState::WaitingForCookies
        )
        && !s.auth_input.text.trim().is_empty();
    let mut input = text_input(&s.auth_input, type_::BODY)
        .key("auth-input")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .single_line()
        .label(field)
        .placeholder(field, t.text_secondary)
        .color(t.text)
        .on_edit(|s: &mut Ui| {
            s.auth_field_error = None;
            &mut s.auth_input
        })
        .on_submit(|s: &mut Ui, _tx| submit_auth(s));
    if state == AuthState::WaitingForPassword {
        input = input.secure().revealed(s.auth_reveal_password);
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
                .child(text("Telegram").font(type_::TITLE).color(t.text)),
        )
        .child(el().w_full().h(1.0).fill(t.separator))
        .child(
            col().w_full().grow(1.0).center().child(
                col()
                    .key("auth-panel")
                    .w(460.0)
                    .padding(20.0)
                    .gap(space::S3)
                    .radius(radius::LG)
                    .fill(t.card)
                    .border(1.0, t.card_border)
                    .child(
                        row()
                            .w_full()
                            .gap(space::S2)
                            .center_y()
                            .child(platform_mark(Platform::Telegram))
                            .child(
                                text(title.to_owned())
                                    .font(type_::TITLE)
                                    .color(t.text)
                                    .grow(1.0)
                                    .min_w(0.0),
                            ),
                    )
                    .child(
                        text(hint.to_owned())
                            .font(type_::LABEL)
                            .color(t.text_secondary)
                            .wrap(),
                    )
                    .child(auth_label(field, t))
                    .child(
                        el().key("auth-input-shell")
                            .w_full()
                            .h(38.0)
                            .px(space::S3)
                            .center_y()
                            .radius(radius::MD)
                            .fill(t.bg)
                            .border(1.0, t.card_border)
                            .child(input),
                    )
                    .child(if submitting {
                        row().gap(space::S2).center_y().child(spinner(t)).child(
                            text("Signing in…")
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        )
                    } else {
                        let mut button = row()
                            .key("auth-submit")
                            .role("button")
                            .label("Continue")
                            .h(38.0)
                            .center()
                            .radius(radius::MD)
                            .fill(if can_submit {
                                tok::accent(0, true)
                            } else {
                                t.control_off
                            });
                        if can_submit {
                            button = button.hover(t.hover).on_press(submit_auth);
                        }
                        button.child(text("Continue").font(type_::LABEL).color(if can_submit {
                            rune::Color::WHITE
                        } else {
                            t.text_secondary
                        }))
                    }),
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
            "Enter the 6-digit code Telegram sent to your other devices or by SMS.",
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
        AuthState::WaitingForQr | AuthState::WaitingForUsername | AuthState::Connected => {
            ("Telegram", "Not waiting for auth input.")
        }
        AuthState::Submitting => ("Signing in", "Finishing Telegram sign-in…"),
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

#[derive(Clone)]
enum ChatItem {
    Date { key: String, label: String },
    Unread,
    Message(DisplayMessage),
}

impl ChatItem {
    fn key(&self) -> String {
        match self {
            Self::Date { key, .. } => key.clone(),
            Self::Unread => String::from("new-messages"),
            Self::Message(display) => format!("row-{}", display.message.id()),
        }
    }
}

#[derive(Clone)]
struct DisplayMessage {
    message: UnifiedMessage,
    first_in_group: bool,
}

fn date_separator_row(label: &str, t: Theme) -> El {
    row().w_full().h(24.0).center().child(
        row()
            .h(22.0)
            .px(10.0)
            .center()
            .radius(radius::MD)
            .fill(t.card.alpha(0.7))
            .child(
                text(label.to_owned())
                    .font(TextStyle::new(10.5, 550.0))
                    .color(t.text_secondary),
            ),
    )
}

fn unread_divider(_t: Theme) -> El {
    let accent = tok::accent(0, true);
    row()
        .key("new-messages-divider")
        .w_full()
        .h(24.0)
        .gap(space::S2)
        .center_y()
        .child(el().grow(1.0).h(1.0).fill(accent))
        .child(
            text("New messages")
                .font(TextStyle::new(10.5, 550.0))
                .color(accent),
        )
        .child(el().grow(1.0).h(1.0).fill(accent))
}

fn danger_color() -> rune::Color {
    rune::oklch(0.62, 0.19, 25.0)
}

fn human_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    let kb = bytes as f64 / 1024.0;
    if kb < 1024.0 {
        format!("{kb:.0} KB")
    } else {
        format!("{:.1} MB", kb / 1024.0)
    }
}

/// Typed placeholder card: an icon, a title, and an optional detail line.
fn media_card(icon: &str, title: &str, detail: &str, t: Theme) -> El {
    row()
        .gap(space::S2)
        .py(2.0)
        .center_y()
        .child(
            el().size(34.0, 34.0)
                .center()
                .radius(radius::MD)
                .fill(tok::accent(3, true).alpha(0.25))
                .child(
                    text(icon.to_owned())
                        .font(TextStyle::new(15.0, 500.0))
                        .color(t.text),
                ),
        )
        .child(
            col()
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(title.to_owned())
                        .font(TextStyle::new(12.0, 560.0))
                        .color(t.text)
                        .truncate(),
                )
                .child(
                    text(detail.to_owned())
                        .font(TextStyle::new(10.0, 450.0))
                        .color(t.text_secondary)
                        .truncate(),
                ),
        )
}

/// Byte ranges of `http(s)://` links in `text`, with trailing sentence
/// punctuation trimmed. Built without slicing so the zero-panic lints hold.
fn url_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    const PREFIXES: [&[u8]; 3] = [b"https://", b"http://", b"mailto:"];
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let prefix = PREFIXES
            .iter()
            .find(|prefix| bytes.get(index..index.saturating_add(prefix.len())) == Some(*prefix));
        let Some(prefix) = prefix else {
            index += 1;
            continue;
        };
        let start = index;
        let mut end = index.saturating_add(prefix.len());
        while end < bytes.len()
            && bytes
                .get(end)
                .copied()
                .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            end += 1;
        }
        let mut stop = end;
        while stop > start {
            match bytes.get(stop.saturating_sub(1)).copied() {
                Some(b'.' | b',' | b')' | b']' | b';' | b':') => stop -= 1,
                _ => break,
            }
        }
        if stop > start {
            ranges.push(start..stop);
        }
        index = end;
    }
    ranges
}

fn link_color(from_me: bool) -> rune::Color {
    // Lighter on the blue-tinted own bubble, brand blue on the neutral card.
    if from_me {
        rune::oklch(0.76, 0.13, 256.0)
    } else {
        tok::accent(0, true)
    }
}

fn message_text(body: &str, t: Theme, from_me: bool) -> El {
    let mut field = text(body.to_owned())
        .font(type_::BODY)
        .color(t.text)
        .wrap_anywhere()
        .selectable(true)
        .shrink()
        .min_w(0.0);
    let color = link_color(from_me);
    let mut spans = Vec::new();
    for range in url_ranges(body) {
        let url = body.get(range.clone()).unwrap_or_default().to_owned();
        spans.push(
            Span::new(range.start, range.end)
                .color(color)
                .underline(color),
        );
        field = field.link(
            rune::Link::new(range, url)
                .hover(rune::LinkPaint::new().underline(color)),
        );
    }
    if !spans.is_empty() {
        field = field.spans(spans);
    }
    field.on_link(|_s: &mut Ui, url: &str, tx: &mut Tx| {
        let _ = tx.open_url(url);
    })
}

fn status_ticks(status: MessageStatus, t: Theme) -> El {
    let (glyph, color, help) = match status {
        MessageStatus::Failed => {
            return row().gap(3.0).center_y().child(
                text("Not sent".to_owned())
                    .font(TextStyle::new(10.0, 550.0))
                    .color(danger_color())
                    .help("Not sent"),
            );
        }
        MessageStatus::Sending => ("◷", t.text_secondary, "Sending"),
        MessageStatus::Sent => ("✓", t.text_secondary, "Sent"),
        MessageStatus::Delivered => ("✓✓", t.text_secondary, "Delivered"),
        MessageStatus::Read => ("✓✓", tok::accent(0, true), "Read"),
    };
    row()
        .gap(3.0)
        .center_y()
        .child(
            text(glyph.to_owned())
                .font(TextStyle::new(10.5, 550.0))
                .color(color)
                .help(help),
        )
}

fn chat_area(s: &Ui, cx: &mut Cx<Ui>, t: Theme) -> El {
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
    let selected_status = selected.map(|room| {
        let sync = s.app.sync_state(room.platform);
        (displayed_platform_status(s, room.platform), sync)
    });
    // Group subtitle: distinct named senders plus our own presence.
    let member_count = selected
        .and_then(|room| s.app.room(room.platform, &room.id))
        .map(|state| {
            let mut names = BTreeSet::new();
            for message in state.messages() {
                if let Some(name) = message.sender_name() {
                    names.insert(name.to_owned());
                }
            }
            names.len().saturating_add(1)
        })
        .unwrap_or(0);
    let header = match selected {
        Some(room) => {
            let (status, sync) = selected_status.unwrap_or((PlatformStatus::UpToDate, None));
            // The header repeats the sidebar status when it is not Up to date;
            // an error shows its detail and a Retry control instead of hiding
            // it in the sidebar. A group also shows its size.
            let status_line = match status {
                PlatformStatus::UpToDate => platform_label(room.platform).to_owned(),
                PlatformStatus::Error => s
                    .auth_error
                    .clone()
                    .unwrap_or_else(|| String::from("Sync stopped.")),
                _ => status_text(status, sync),
            };
            let subtitle = {
                // T-29: the header shows "X is typing..." while the indicator
                // is live; the name falls back to the room name.
                let typing_line = s
                    .typing
                    .as_ref()
                    .filter(|typing| {
                        typing.platform == room.platform
                            && typing.room.as_str() == room.id.as_str()
                            && typing.until > now_ms()
                    })
                    .map(|typing| {
                        let who = typing
                            .name
                            .clone()
                            .unwrap_or_else(|| room.name.clone());
                        format!("{who} is typing...")
                    });
                match typing_line {
                    Some(line) => line,
                    None if member_count > 2 => format!("{member_count} members · {status_line}"),
                    None => status_line,
                }
            };
            let subtitle_color = if status == PlatformStatus::UpToDate {
                t.text_secondary
            } else {
                status_color(status, t)
            };
            let trailing = match status {
                PlatformStatus::Error => retry_button(room.platform, t),
                PlatformStatus::HistoryMissing => relink_button(t),
                _ if room.platform == Platform::Slack => row()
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
                    .child(text("Sign out").font(type_::LABEL).color(t.text_secondary)),
                _ => el(),
            };
            // Mute lives in the room header (T-27), out of the list toolbar.
            let mute_key = (room.platform, room.id.clone());
            let muted = s
                .app
                .room(room.platform, &room.id)
                .is_some_and(|state| state.is_muted(now_ms()));
            let mute = row()
                .key("mute-room")
                .role("button")
                .label(if muted { "Unmute" } else { "Mute" })
                .h(30.0)
                .px(10.0)
                .center()
                .radius(radius::MD)
                .fill(t.card)
                .hover(t.hover)
                .on_press(move |s: &mut Ui| toggle_room_mute(s, mute_key.clone()))
                .child(
                    text(if muted { "Unmute" } else { "Mute" })
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                );
            let search = row()
                .key("chat-search-toggle")
                .role("button")
                .label("Search in conversation")
                .h(30.0)
                .px(10.0)
                .center()
                .radius(radius::MD)
                .fill(t.card)
                .hover(t.hover)
                .on_press(|s: &mut Ui| {
                    s.chat_search_open = !s.chat_search_open;
                })
                .child(text("Search").font(type_::LABEL).color(t.text_secondary));
            row()
                .key("chat-header")
                .w_full()
                .h(58.0)
                .px(16.0)
                .gap(space::S2)
                .center_y()
                .fill(t.card.alpha(0.4))
                .child(avatar(&room.name))
                .child(
                    col()
                        .key("chat-title")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            row()
                                .gap(space::S2)
                                .center_y()
                                .shrink()
                                .min_w(0.0)
                                .child(
                                    text(room_title(s, room))
                                        .font(type_::TITLE)
                                        .color(t.text)
                                        .truncate()
                                        .shrink()
                                        .min_w(0.0),
                                )
                                .child(platform_badge(room.platform)),
                        )
                        .child(
                            text(subtitle)
                                .font(type_::LABEL)
                                .color(subtitle_color)
                                .truncate(),
                        ),
                )
                .child(search)
                .child(trailing)
                .child(mute)
        }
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
    let now = now_ms();
    let query = if s.chat_search_open {
        s.chat_search.text.trim().to_lowercase()
    } else {
        String::new()
    };
    let mut items: Vec<ChatItem> = Vec::with_capacity(messages.len().saturating_add(4));
    let mut prev_sender: Option<(bool, Option<String>)> = None;
    let mut prev_ts: Option<i64> = None;
    let mut prev_day: Option<i64> = None;
    for message in &messages {
        if !query.is_empty()
            && !content_text(message.content())
                .to_lowercase()
                .contains(&query)
        {
            continue;
        }
        let day = local_day(message.timestamp()).unwrap_or(0);
        if date_separator(prev_day.is_some(), prev_day.unwrap_or(0), day) {
            items.push(ChatItem::Date {
                key: format!("date-{day}"),
                label: day_separator_label(message.timestamp(), now),
            });
        }
        if s.first_unread.as_ref().is_some_and(|id| id == message.id()) {
            items.push(ChatItem::Unread);
        }
        let sender = (
            message.is_from_me(),
            message.sender_name().map(str::to_owned),
        );
        let same_sender = prev_sender.as_ref() == Some(&sender) && prev_day == Some(day);
        let gap = prev_ts.map_or(i64::MAX, |prev| message.timestamp().saturating_sub(prev));
        let first_in_group = !group_continues(same_sender, gap);
        items.push(ChatItem::Message(DisplayMessage {
            message: message.clone(),
            first_in_group,
        }));
        prev_sender = Some(sender);
        prev_ts = Some(message.timestamp());
        prev_day = Some(day);
    }
    let empty = messages.is_empty();
    let no_matches = items.is_empty() && !empty;
    let message_count = items.len();
    // The bubble cap follows the message pane: ~66% of its width, clamped to a
    // sensible pixel range. Read after layout, so the first frame uses the
    // fallback and the next settles.
    let bubble_max = cx
        .layout_size("messages-scroll")
        .map_or(640.0, |[width, _]| (width * 0.66).clamp(240.0, 620.0));
    let row_keys = items.clone();
    let rows = items;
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
            } else if no_matches {
                empty_hint("No messages match", t)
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
                            row_keys
                                .get(i)
                                .map_or(Cow::Borrowed("row"), |item| Cow::Owned(item.key()))
                        },
                        move |s: &Ui, i| {
                            let Some(item) = rows.get(i) else {
                                return el();
                            };
                            match item {
                                ChatItem::Date { label, .. } => date_separator_row(label, t),
                                ChatItem::Unread => unread_divider(t),
                                ChatItem::Message(display) => {
                                    let highlighted = s
                                        .highlight
                                        .as_ref()
                                        .is_some_and(|id| id == display.message.id());
                                    let hovered = s
                                        .hovered
                                        .as_ref()
                                        .is_some_and(|id| id == display.message.id());
                                    let message_id = display.message.id().clone();
                                    let line = message_row(display, highlighted, t, bubble_max, hovered);
                                    // T-29: hovering a row reveals its Reply
                                    // control; the hover state is UI-only.
                                    line.on_hover_change(
                                        move |s: &mut Ui, entered: bool, _tx| {
                                            if entered {
                                                s.hovered = Some(message_id.clone());
                                            } else if s
                                                .hovered
                                                .as_ref()
                                                .is_some_and(|id| *id == message_id)
                                            {
                                                s.hovered = None;
                                            }
                                        },
                                    )
                                }
                            }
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
                .label(format!("Jump to latest, {pending_new} new messages"))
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
                    text(format!("Jump to latest ({pending_new}) ↓"))
                        .font(type_::LABEL)
                        .color(rune::Color::WHITE),
                ),
        );
    }
    // T-29: the composer stack. Notice, reply bar, attachment chip and emoji
    // panel sit above the multiline input; Attach/Emoji/Send stay bottom
    // aligned while the field auto-grows (rune `auto_grow`, 1..6 lines, then
    // scrolls). Enter sends, Shift+Enter breaks a line (rune text_input).
    let mut composer_stack = col().key("composer-stack").w_full().gap(space::S2);
    if let Some(notice) = s.composer_notice.as_ref() {
        composer_stack = composer_stack.child(
            row()
                .key("composer-notice")
                .w_full()
                .px(16.0)
                .child(
                    text(notice.clone())
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    }
    if let Some(reply) = s.reply_to.as_ref() {
        let label = reply.label.clone();
        let preview = reply.preview.clone();
        composer_stack = composer_stack.child(
            row()
                .key("reply-bar")
                .w_full()
                .px(16.0)
                .gap(space::S2)
                .center_y()
                .child(el().w(3.0).h(30.0).fill(tok::accent(0, true)).radius(radius::SM))
                .child(
                    col()
                        .key("reply-quote")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(format!("Replying to {label}"))
                                .font(TextStyle::new(10.5, 560.0))
                                .color(t.text_secondary)
                                .truncate(),
                        )
                        .child(
                            text(preview)
                                .font(type_::LABEL)
                                .color(t.text_secondary)
                                .truncate(),
                        ),
                )
                .child(
                    row()
                        .key("reply-cancel")
                        .role("button")
                        .label("Cancel reply")
                        .on_press(|s: &mut Ui| {
                            s.reply_to = None;
                        })
                        .child(
                            text("✕")
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        ),
                ),
        );
    }
    if let Some(attachment) = s.attachment.as_ref() {
        // T-29 polish: a padded tray above the input, aligned with the
        // input's left edge, holding one rounded chip (icon, name, size, x).
        let name = attachment.name.clone();
        let size = human_size(attachment.size);
        composer_stack = composer_stack.child(
            row()
                .key("attachment-tray")
                .w_full()
                .px(16.0)
                .child(
                    row()
                        .key("attachment-chip")
                        .gap(space::S2)
                        .center_y()
                        .px(space::S3)
                        .py(6.0)
                        .radius(radius::MD)
                        .fill(t.card)
                        .border(1.0, t.card_border)
                        .child(text("📄").font(type_::BODY).color(t.text))
                        .child(
                            text(name)
                                .font(type_::LABEL)
                                .color(t.text)
                                .truncate()
                                .max_w(320.0),
                        )
                        .child(
                            text(size)
                                .font(type_::LABEL)
                                .color(t.text_secondary),
                        )
                        .child(
                            row()
                                .key("attachment-remove")
                                .role("button")
                                .label("Remove attachment")
                                .focusable(true)
                                .on_press(|s: &mut Ui| {
                                    // T-29 review: discarding the chip drops
                                    // its paste temp file.
                                    if let Some(attachment) = s.attachment.take() {
                                        drop_paste_file(&s.data_dir, &attachment.path);
                                    }
                                })
                                .child(
                                    text("✕")
                                        .font(type_::LABEL)
                                        .color(t.text_secondary),
                                ),
                        ),
                ),
        );
    }
    if s.emoji_open {
        let mut panel = row()
            .key("emoji-panel")
            .w_full()
            .px(16.0)
            .flex_wrap()
            .gap(space::S2);
        for emoji in EMOJI {
            panel = panel.child(
                row()
                    .key(format!("emoji-{emoji}"))
                    .role("button")
                    .label(format!("Insert {emoji}"))
                    .px(6.0)
                    .center()
                    .radius(radius::SM)
                    .hover(t.hover)
                    .on_press(move |s: &mut Ui| {
                        s.composer.insert(emoji);
                    })
                    .child(text(emoji).font(type_::BODY).color(t.text)),
            );
        }
        composer_stack = composer_stack.child(panel);
    }
    let field = text_input(&s.composer, type_::BODY)
        .key("composer")
        .w_full()
        .label("Message")
        .placeholder("Message", t.text_secondary)
        .color(t.text)
        .on_edit(|s: &mut Ui| &mut s.composer)
        .on_submit(|s: &mut Ui, _tx| send_from_composer(s))
        .on_input_change(|s: &mut Ui, tx: &mut Tx| on_composer_change(s, tx))
        .on_input_paste(|s: &mut Ui, content: &ClipboardContent, _tx| {
            paste_into_composer(s, content)
        });
    let composer_shell = el()
        .key("composer-shell")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        // T-29 polish: the input is never shorter than the action buttons;
        // multiline drafts grow it to ~6 lines, then it scrolls.
        .min_h(40.0)
        .center_y()
        .px(space::S3)
        .py(4.0)
        .radius(radius::MD)
        .fill(t.card)
        .border(
            1.0,
            if s.drop_hover {
                tok::accent(0, true)
            } else {
                t.card_border
            },
        )
        .on_drop_files(|s: &mut Ui, paths: &[PathBuf], _tx| {
            if let Some(path) = paths.first() {
                let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
                accept_attachment(s, path.clone(), size);
            }
        })
        .accepts_files(|path: &Path| path.is_file())
        .on_drop_hover(|s: &mut Ui, hovering: bool, _tx| {
            s.drop_hover = hovering;
        })
        .child(auto_grow(field, 1, 6));
    let send_empty = s.composer.text.trim().is_empty() && s.attachment.is_none();
    composer_stack = composer_stack.child(
        row()
            .key("composer-bar")
            .w_full()
            .px(16.0)
            .py(space::S3)
            .gap(space::S2)
            .items_end()
            .fill(t.card.alpha(0.5))
            .child(composer_shell)
            .child(
                row()
                    .key("attach-button")
                    .role("button")
                    .label("Attach file")
                    .help("Attach a file")
                    .h(40.0)
                    .px(10.0)
                    .center()
                    .radius(radius::MD)
                    .fill(t.card)
                    .hover(t.hover)
                    .on_press_tx(|_s: &mut Ui, tx: &mut Tx| {
                        let options = FileDialogOptions {
                            title: String::from("Attach a file"),
                            ..Default::default()
                        };
                        tx.open_file(options, |s: &mut Ui, result, _tx| match result {
                            Ok(Some(path)) => {
                                let size = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                                accept_attachment(s, path, size);
                            }
                            Ok(None) => {}
                            Err(error) => s.composer_notice = Some(error.to_string()),
                        });
                    })
                    .child(text("📎").font(type_::BODY).color(t.text_secondary)),
            )
            .child(
                row()
                    .key("emoji-button")
                    .role("button")
                    .label("Emoji picker")
                    .help("Emoji")
                    .h(40.0)
                    .px(10.0)
                    .center()
                    .radius(radius::MD)
                    .fill(t.card)
                    .hover(t.hover)
                    .on_press(|s: &mut Ui| {
                        s.emoji_open = !s.emoji_open;
                    })
                    .child(text("😊").font(type_::BODY).color(t.text_secondary)),
            )
            .child(
                row()
                    .key("send")
                    .role("button")
                    .label("Send")
                    .disabled(send_empty)
                    .h(40.0)
                    .px(16.0)
                    .center()
                    .radius(radius::MD)
                    .fill(if send_empty {
                        tok::accent(0, true).alpha(0.45)
                    } else {
                        tok::accent(0, true)
                    })
                    .hover(t.hover)
                    .on_press(send_from_composer)
                    .child(text("Send").font(type_::LABEL).color(rune::Color::WHITE)),
            ),
    );
    body = body.child(composer_stack);

    let mut chat = col()
        .key("chat")
        .h_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0)
        .fill(t.bg.alpha(0.25))
        .child(header)
        .child(el().w_full().h(1.0).fill(t.separator));
    if s.chat_search_open {
        chat = chat.child(
            row()
                .key("chat-search-bar")
                .w_full()
                .px(16.0)
                .py(space::S2)
                .gap(space::S2)
                .center_y()
                .child(
                    el().key("chat-search-shell")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .h(32.0)
                        .px(space::S3)
                        .center_y()
                        .radius(radius::MD)
                        .fill(t.card)
                        .border(1.0, t.card_border)
                        .child(
                            text_input(&s.chat_search, type_::BODY)
                                .key("chat-search")
                                .w_full()
                                .single_line()
                                .label("Search this conversation")
                                .color(t.text)
                                .on_edit(|s: &mut Ui| &mut s.chat_search),
                        ),
                )
                .child(
                    row()
                        .key("chat-search-close")
                        .role("button")
                        .label("Close search")
                        .h(32.0)
                        .px(12.0)
                        .center()
                        .radius(radius::MD)
                        .fill(t.card)
                        .hover(t.hover)
                        .on_press(|s: &mut Ui| {
                            s.chat_search_open = false;
                            s.chat_search = TextEdit::new("");
                        })
                        .child(text("Close").font(type_::LABEL).color(t.text_secondary)),
                ),
        );
    }
    chat.child(body)
}

fn message_row(
    display: &DisplayMessage,
    highlighted: bool,
    t: Theme,
    max_w: f32,
    hovered: bool,
) -> El {
    let message = &display.message;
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
        .min_w(0.0)
        .max_w(max_w)
        .fill(fill)
        .border(
            if highlighted { 2.0 } else { 1.0 },
            if highlighted {
                tok::accent(3, true)
            } else {
                t.card_border
            },
        );
    // In groups the sender name and avatar appear only on the first bubble of
    // a run; grouping itself is the proven `group_continues` law.
    let sender = message.sender_name().unwrap_or("Unknown");
    if !from_me && display.first_in_group {
        bubble = bubble.child(
            text(sender.to_owned())
                .font(TextStyle::new(10.5, 560.0))
                .color(name_color(sender)),
        );
    }
    bubble = match message.content() {
        MessageContent::Text(body) => bubble.child(message_text(body, t, from_me)),
        MessageContent::Image { url } => {
            bubble.child(media_card("🖼", &file_name_from_url(url), "Photo", t))
        }
        MessageContent::File { name, size, .. } => {
            let detail = human_size(*size);
            bubble.child(media_card(
                "📄",
                name,
                if detail.is_empty() { "File" } else { &detail },
                t,
            ))
        }
        MessageContent::Sticker { .. } => bubble.child(media_card("🩷", "Sticker", "Sticker", t)),
        MessageContent::Voice { name, size } => {
            let detail = human_size(*size);
            bubble.child(media_card(
                "🎤",
                name,
                if detail.is_empty() {
                    "Voice message"
                } else {
                    &detail
                },
                t,
            ))
        }
        MessageContent::Unsupported => bubble.child(
            text("Unsupported message".to_owned())
                .font(type_::BODY)
                .color(t.text_secondary)
                .wrap_anywhere(),
        ),
    };
    // Time on every bubble (full local date on hover); ticks for our own.
    let mut meta = row().w_full().items_end().gap(4.0).center_y().child(
        text(clock_time(message.timestamp()))
            .font(TextStyle::new(9.5, 450.0))
            .color(t.text_secondary)
            .help(full_date(message.timestamp())),
    );
    if from_me {
        meta = meta.child(status_ticks(message.status(), t));
        // T-29 polish: Retry lives on the failed bubble's own status line
        // ("Not sent · Retry"), a real focusable button, not loose text at
        // the pane edge.
        if message.status() == MessageStatus::Failed {
            meta = meta
                .child(
                    text("·")
                        .font(TextStyle::new(10.0, 550.0))
                        .color(t.text_secondary),
                )
                .child(message_retry_button(
                    message.platform(),
                    message.room_id().clone(),
                    message.id().clone(),
                    t,
                ));
        }
    }
    bubble = bubble.child(meta);

    let mut line = row().w_full().gap(space::S2);
    if from_me {
        line = line.child(el().grow(1.0)).child(bubble);
    } else {
        // Keep the left edge aligned: the avatar slot stays on later bubbles.
        line = line.child(if display.first_in_group {
            avatar(sender)
        } else {
            el().w(36.0)
        });
        line = line.child(bubble).child(el().grow(1.0));
    }
    // T-29: hovering a row reveals Reply. The Failed row's Retry lives on
    // its status line inside the bubble (above), not out here.
    if hovered {
        let label = message.sender_name().unwrap_or("You").to_owned();
        let preview = content_text(message.content()).to_owned();
        let message_id = message.id().clone();
        line = line.child(
            row()
                .key(format!("msg-reply-{}", message.id()))
                .role("button")
                .label("Reply")
                .on_press(move |s: &mut Ui| {
                    s.reply_to = Some(ReplyTarget {
                        message_id: message_id.clone(),
                        label: label.clone(),
                        preview: preview.clone(),
                    });
                })
                .child(
                    text("Reply")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );
    }
    line.motion(motion::SNAPPY)
}

/// T-29: the Retry control on a failed bubble's status line: a real focusable
/// button (Tab order, hover wash, Space or Enter presses it) that re-sends
/// under the same row.
fn message_retry_button(
    platform: Platform,
    room: RoomId,
    message_id: MessageId,
    t: Theme,
) -> El {
    let press_room = room.clone();
    let press_id = message_id.clone();
    let key_room = room.clone();
    let key_id = message_id.clone();
    let discard_press_room = room.clone();
    let discard_press_id = message_id.clone();
    let discard_key_room = room.clone();
    let discard_key_id = message_id.clone();
    let retry_key = format!("msg-retry-{}", key_id);
    let discard_key = format!("msg-discard-{}", key_id);
    row()
        .key(retry_key)
        .role("button")
        .label("Retry")
        .focusable(true)
        .center()
        .px(4.0)
        .radius(radius::SM)
        .hover(t.hover)
        .on_press(move |s: &mut Ui| {
            retry_failed_send(s, platform, press_room.clone(), press_id.clone());
        })
        .child(
            // T-29 review round 3: the Enter-retry handler lives on the Retry
            // label only, so a key on the sibling Discard no longer bubbles
            // into it and re-sends.
            text("Retry")
                .font(type_::LABEL)
                .color(danger_color())
                .on_key(move |s: &mut Ui, key: &KeyEvent, _tx: &mut Tx| {
                    if key.key != Key::Enter {
                        return false;
                    }
                    retry_failed_send(s, platform, key_room.clone(), key_id.clone());
                    true
                }),
        )
        .child(
            row()
                .key(discard_key)
                .role("button")
                .label("Discard")
                .focusable(true)
                .center()
                .px(4.0)
                .radius(radius::SM)
                .hover(t.hover)
                .on_press(move |s: &mut Ui| {
                    discard_failed_row(
                        s,
                        platform,
                        discard_press_room.clone(),
                        discard_press_id.clone(),
                    );
                })
                // T-29 review round 3: Discard owns its keys (Enter/Space),
                // consuming them before any ancestor handler sees them.
                .on_key(move |s: &mut Ui, key: &KeyEvent, _tx: &mut Tx| {
                    let enter = key.key == Key::Enter;
                    let space = matches!(&key.key, Key::Text(text) if text == " ");
                    if !enter && !space {
                        return false;
                    }
                    discard_failed_row(
                        s,
                        platform,
                        discard_key_room.clone(),
                        discard_key_id.clone(),
                    );
                    true
                })
                .child(
                    text("✕")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        )
}

fn file_name_from_url(url: &str) -> String {
    let name = url.rsplit('/').next().unwrap_or(url);
    if name.is_empty() {
        String::from("Photo")
    } else {
        name.to_owned()
    }
}

fn empty_hint(label: &str, t: Theme) -> El {
    el().key("empty").w_full().h(80.0).center().child(
        text(label.to_owned())
            .font(type_::BODY)
            .color(t.text_secondary),
    )
}

/// T-29: composer send: an optimistic Sending row per part (text, then the
/// attachment), each dispatched to the provider with its request id. Draft,
/// reply, attachment and notice clear on dispatch.
fn send_from_composer(s: &mut Ui) {
    let body = s.composer.text.trim().to_owned();
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    if body.is_empty() && s.attachment.is_none() {
        return;
    }
    let reply = s.reply_to.clone();
    let mut dispatched = false;
    if !body.is_empty() {
        dispatched = dispatch_text_send(s, platform, room_id.clone(), body, reply.as_ref());
    }
    // T-29 review: the paste temp file survives the enqueue - the provider
    // reads it after - and dies with the row's ack, its final enqueue
    // failure, a chip/row discard, or the startup sweep.
    if let Some(attachment) = s.attachment.take() {
        dispatched = dispatch_file_send(s, platform, room_id.clone(), attachment) || dispatched;
    }
    if dispatched {
        s.composer.text.clear();
        s.composer.set_caret(0);
        s.reply_to = None;
        s.composer_notice = None;
        s.drafts.set(platform, &room_id, "");
        s.typing_last = None;
        send_typing_to(s, platform, room_id, false);
    }
}

/// T-29: insert the optimistic Sending row (persisted immediately), hand the
/// text to the provider and track its request id. Returns whether the
/// provider accepted the command.
fn dispatch_text_send(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    body: String,
    reply_to: Option<&ReplyTarget>,
) -> bool {
    let local_id = next_local_id(s);
    let message = local_send_message(
        platform,
        room_id.clone(),
        local_id.clone(),
        now_ms(),
        MessageContent::Text(body.clone()),
    );
    insert_local_row(s, &message);
    let result = send_text_to(
        s,
        platform,
        room_id.clone(),
        &body,
        reply_to.map(|reply| reply.message_id.clone()),
    );
    let accepted = result.is_ok();
    track_send(s, platform, room_id, local_id, result);
    accepted
}

/// T-29: the same pipeline for a picked file (document).
fn dispatch_file_send(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    attachment: PendingAttachment,
) -> bool {
    let local_id = next_local_id(s);
    let message = local_send_message(
        platform,
        room_id.clone(),
        local_id.clone(),
        now_ms(),
        MessageContent::File {
            name: attachment.name.clone(),
            size: attachment.size,
            path: Some(attachment.path.to_string_lossy().into_owned()),
        },
    );
    insert_local_row(s, &message);
    let result = send_file_to(s, platform, room_id.clone(), &attachment.path);
    let accepted = result.is_ok();
    // T-29 review round 3: an enqueue failure keeps the paste file - the row
    // is persisted Failed with that path and stays retryable. Deletion only
    // happens on ack, on a discard, or at the reference-aware startup sweep.
    track_send(s, platform, room_id, local_id, result);
    accepted
}

/// T-29: persist and show the optimistic row before the provider sees it.
fn insert_local_row(s: &mut Ui, message: &UnifiedMessage) {
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.upsert_message(message)
    {
        let text = format!("store upsert failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
    s.app.reduce(AppAction::SendLocal {
        message: message.clone(),
    });
}

/// T-29 review: insert one delivered message through the store and the
/// reducer: the echo-release and overflow paths share it.
fn insert_delivered_message(s: &mut Ui, message: &UnifiedMessage) {
    let mut inserted = false;
    if let Some(store) = s.store.as_ref() {
        match store.upsert_message(message) {
            Ok(is_new) => inserted = is_new,
            Err(error) => {
                let text = format!("store upsert failed: {error}");
                eprintln!("chatmux: {text}");
                s.store_error = Some(text);
            }
        }
    }
    s.app.reduce(AppAction::MessageArrived {
        message: message.clone(),
        is_new_row: inserted,
    });
}

/// T-29: record the provider's request id against the local row, or fail the
/// row at once when the command was not even enqueued. Bounded: past the cap
/// the oldest unacked marker fails instead of leaking.
fn track_send(
    s: &mut Ui,
    platform: Platform,
    room: RoomId,
    local_id: MessageId,
    result: Result<MessageId, CoreError>,
) {
    match result {
        Ok(req_id) => {
            while s.pending_sends.len() >= PENDING_SEND_CAP {
                if let Some(stale) = s.pending_sends.pop_front() {
                    fail_send_row(
                        s,
                        stale.platform,
                        &stale.room,
                        &stale.local_id,
                        MessageStatus::Failed,
                    );
                }
            }
            s.pending_sends.push_back(PendingSend {
                req_id,
                local_id,
                platform,
                room,
                deadline: Instant::now() + SEND_TIMEOUT,
            });
        }
        Err(error) => {
            s.composer_notice = Some(error.to_string());
            fail_send_row(s, platform, &room, &local_id, MessageStatus::Failed);
        }
    }
}

/// T-29 review round 2: record an ack's invented id against its otid, so the
/// echo carrying the REAL server id can replace it. Bounded: past the cap the
/// oldest entry is dropped.
fn push_otid(s: &mut Ui, otid: MessageId, meta_id: MessageId) {
    while s.otid_index.len() >= OTID_INDEX_CAP
        && s.otid_index.pop_front().is_some()
    {}
    s.otid_index.push_back((otid, meta_id));
}

/// T-29 review round 2: discard a failed send: the row leaves the room, its
/// SQLite row goes with it, and its paste temp file too.
fn discard_failed_row(s: &mut Ui, platform: Platform, room: RoomId, message_id: MessageId) {
    let paste = s.app.room(platform, &room).and_then(|state| {
        state
            .messages()
            .find(|message| message.id() == &message_id)
            .and_then(|message| match message.content() {
                MessageContent::File { path: Some(path), .. } => Some(path.clone()),
                _ => None,
            })
    });
    s.app.reduce(AppAction::RowDiscarded {
        platform,
        room_id: room.clone(),
        message_id: message_id.clone(),
    });
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.delete_message(platform, &room, &message_id)
    {
        let text = format!("store discard failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
    if let Some(path) = paste {
        drop_paste_file(&s.data_dir, Path::new(&path));
    }
}

/// T-29: mark one send row with a status in RAM and SQLite; the failure and
/// timeout paths share it.
fn fail_send_row(
    s: &mut Ui,
    platform: Platform,
    room: &RoomId,
    local_id: &MessageId,
    status: MessageStatus,
) {
    s.app.reduce(ProviderEvent::MessageStatusUpdated {
        platform,
        room_id: room.clone(),
        message_id: local_id.clone(),
        status,
    });
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.advance_status(platform, room, local_id, status)
    {
        let text = format!("store status update failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
}

/// T-29: disconnect, sign-out and crash fail every pending send of one
/// platform; no marker may leak.
fn fail_platform_pending(s: &mut Ui, platform: Platform) {
    let stale: Vec<(RoomId, MessageId)> = s
        .pending_sends
        .iter()
        .filter(|pending| pending.platform == platform)
        .map(|pending| (pending.room.clone(), pending.local_id.clone()))
        .collect();
    s.pending_sends.retain(|pending| pending.platform != platform);
    for (room, local_id) in stale {
        fail_send_row(s, platform, &room, &local_id, MessageStatus::Failed);
    }
}

/// T-29: the client-generated local id of the next send row. T-29 review:
/// `local-<launch nonce>-<seq>-<random>`, unique across restarts; T-29 review
/// round 2 adds the random component and a store check, so a fresh id never
/// equals a persisted one.
fn next_local_id(s: &mut Ui) -> MessageId {
    let mut attempts = 0_usize;
    loop {
        s.send_seq = s.send_seq.saturating_add(1);
        let candidate = local_id(s.launch_nonce, s.send_seq, random_nonce());
        let held = s
            .store
            .as_ref()
            .is_some_and(|store| store.has_message_id(&candidate).unwrap_or(true));
        attempts = attempts.saturating_add(1);
        if !held || attempts >= 4 {
            return candidate;
        }
    }
}

/// T-29 review round 2: the random component of a local id; the clock is the
/// fallback when the OS RNG refuses.
fn random_nonce() -> u64 {
    getrandom::u64().unwrap_or_else(|_| u64::try_from(now_ms()).unwrap_or(0))
}

/// T-29: retry a Failed row: the reducer moves it Failed -> Sending under the
/// same id (laws `retry_only_from_failed`, `retry_reuses_row`), SQLite follows,
/// and the content is re-dispatched with a fresh request id.
fn retry_failed_send(s: &mut Ui, platform: Platform, room: RoomId, message_id: MessageId) {
    let Some(content) = s.app.room(platform, &room).and_then(|state| {
        state
            .messages()
            .find(|message| message.id() == &message_id)
            .map(|message| message.content().clone())
    }) else {
        return;
    };
    // T-29 review: a file retry re-validates the stored path before anything
    // moves: it must exist, be a regular file and fit the cap (metadata only,
    // never reads the body). The row keeps its Failed status with a reason.
    if let MessageContent::File {
        path: Some(path),
        name, ..
    } = &content
        && let Err(reason) = attachment_retry_check(Path::new(path), MAX_ATTACHMENT_BYTES)
    {
        s.composer_notice = Some(format!("{name}: {reason}"));
        return;
    }
    // T-29 review: the dispatch rides on the reducer's transition, so a
    // double activation (a second press while the row is already Sending)
    // sends once.
    if !s.app.reduce(AppAction::SendRetry {
        platform,
        room_id: room.clone(),
        message_id: message_id.clone(),
    }) {
        return;
    }
    if let Some(store) = s.store.as_ref()
        && let Err(error) = store.retry_status(platform, &room, &message_id)
    {
        let text = format!("store retry failed: {error}");
        eprintln!("chatmux: {text}");
        s.store_error = Some(text);
    }
    let result = match content {
        MessageContent::Text(body) => send_text_to(s, platform, room.clone(), &body, None),
        MessageContent::File { path: Some(path), .. } => {
            send_file_to(s, platform, room.clone(), Path::new(&path))
        }
        _ => Err(CoreError::Provider(String::from("nothing to retry"))),
    };
    track_send(s, platform, room, message_id, result);
}

/// T-29: a composer edit keeps the room's draft current (law
/// `draft_isolation_other_room`) and fires the throttled typing signal.
fn on_composer_change(s: &mut Ui, _tx: &mut Tx) {
    if let Some((platform, room_id)) = s.selected.clone() {
        s.drafts
            .set(platform, &room_id, s.composer.text.trim_end());
    }
    maybe_send_typing(s);
}

/// T-29: the throttled typing signal: the first always goes, later ones only
/// after TYPING_QUIET_MS (laws `typing_first_emits`,
/// `typing_throttled_within_quiet`, `typing_emits_after_quiet`). An empty
/// composer cancels immediately.
fn maybe_send_typing(s: &mut Ui) {
    let Some((platform, room_id)) = s.selected.clone() else {
        return;
    };
    if s.composer.text.trim().is_empty() {
        s.typing_last = None;
        send_typing_to(s, platform, room_id, false);
        return;
    }
    let now = now_ms();
    let last = s.typing_last.unwrap_or(0);
    if typing_emits(s.typing_last.is_some(), now, last, TYPING_QUIET_MS) {
        s.typing_last = Some(now);
        send_typing_to(s, platform, room_id, true);
    }
}

/// T-29: paste handling: a clipboard image becomes a temp-file attachment
/// chip (USE RUNE: `ClipboardContent::image()`).
fn paste_into_composer(s: &mut Ui, content: &ClipboardContent) -> bool {
    let Some(image) = content.image() else {
        return false;
    };
    let dir = s.data_dir.join("pastes");
    let path = dir.join(format!("paste-{}.png", now_ms()));
    if std::fs::create_dir_all(&dir).is_err() || std::fs::write(&path, image.png()).is_err() {
        s.composer_notice = Some(String::from("could not save the pasted image"));
        return true;
    }
    let size = u64::try_from(image.png().len()).unwrap_or(0);
    accept_attachment(s, path, size);
    true
}

/// T-29: accept one picked/dropped/pasted file: platform support and the size
/// cap gate it; the winner becomes the attachment chip.
fn accept_attachment(s: &mut Ui, path: PathBuf, size: u64) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| String::from("file"));
    let Some(platform) = s.selected.as_ref().map(|(platform, _)| *platform) else {
        return;
    };
    if !platform_supports_files(platform) {
        s.composer_notice =
            Some(format!("not supported on {}", platform_label(platform)));
        return;
    }
    if size > MAX_ATTACHMENT_BYTES {
        s.composer_notice = Some(format!(
            "{} is over the {} cap",
            name,
            human_size(MAX_ATTACHMENT_BYTES)
        ));
        return;
    }
    s.attachment = Some(PendingAttachment { path, name, size });
    s.composer_notice = None;
}

/// T-29: which platforms can receive a document send.
fn platform_supports_files(platform: Platform) -> bool {
    matches!(
        platform,
        Platform::Telegram | Platform::WhatsApp | Platform::Slack
    )
}

/// T-29 review: the file retry's path gate: exists, a regular file, within
/// the cap. Metadata only, never reads the body.
pub fn attachment_retry_check(path: &Path, cap: u64) -> Result<(), String> {
    match std::fs::metadata(path) {
        Err(error) => Err(format!("file is gone ({error})")),
        Ok(meta) if !meta.is_file() => Err(String::from("not a regular file")),
        Ok(meta) if meta.len() > cap => Err(format!("over the {} cap", human_size(cap))),
        Ok(_) => Ok(()),
    }
}

/// T-29 review: remove one paste temp file (after dispatch, success or
/// failure).
pub fn drop_paste_file(data_dir: &Path, path: &Path) {
    if path.starts_with(data_dir.join("pastes"))
        && let Err(error) = std::fs::remove_file(path)
    {
        eprintln!("chatmux: paste file {} not removed: {error}", path.display());
    }
}

/// T-29 review: startup sweep of `<data>/pastes`: paste temp files only live
/// for one session. T-29 review round 2: a file a persisted row still
/// references (a Failed row kept for Retry) survives the sweep. Returns how
/// many files it removed.
pub fn sweep_pastes(data_dir: &Path, referenced: &BTreeSet<String>) -> usize {
    let dir = data_dir.join("pastes");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0_usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if referenced.contains(path.to_string_lossy().as_ref()) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed = removed.saturating_add(1);
        }
    }
    removed
}

/// L4: every send takes its capability token from AppState, so no platform can
/// send while it is not Connected. There is no mock fallback in any build.
/// Returns the provider's request id (T-29 send pipeline).
fn send_text_to(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    body: &str,
    reply_to: Option<MessageId>,
) -> Result<MessageId, CoreError> {
    match platform {
        Platform::Telegram => match s.telegram.as_ref() {
            Some(provider) => match s.app.connected::<TelegramMark>(Platform::Telegram) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => match s.wa_native.as_ref() {
                Some(provider) => match s.app.connected::<provider_whatsapp::WhatsAppMark>(
                    Platform::WhatsApp,
                ) {
                    Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
            WhatsAppBackend::Sidecar => match s.whatsapp.as_ref() {
                Some(provider) => match s.app.connected::<WhatsAppMark>(Platform::WhatsApp) {
                    Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
        },
        Platform::Instagram => match s.instagram.as_ref() {
            Some(provider) => match s.app.connected::<InstagramMark>(Platform::Instagram) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Messenger => match s.messenger.as_ref() {
            Some(provider) => match s.app.connected::<MessengerMark>(Platform::Messenger) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Slack => match s.slack.as_ref() {
            Some(provider) => match s.app.connected::<SlackMark>(Platform::Slack) {
                Some(token) => provider.send_text(&token, &room_id, body, reply_to.as_ref()),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
    }
}

/// T-29: file sends through the same L4 token gate.
fn send_file_to(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    path: &Path,
) -> Result<MessageId, CoreError> {
    match platform {
        Platform::Telegram => match s.telegram.as_ref() {
            Some(provider) => match s.app.connected::<TelegramMark>(Platform::Telegram) {
                Some(token) => provider.send_file(&token, &room_id, path),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => match s.wa_native.as_ref() {
                Some(provider) => match s.app.connected::<provider_whatsapp::WhatsAppMark>(
                    Platform::WhatsApp,
                ) {
                    Some(token) => provider.send_file(&token, &room_id, path),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
            WhatsAppBackend::Sidecar => match s.whatsapp.as_ref() {
                Some(provider) => match s.app.connected::<WhatsAppMark>(Platform::WhatsApp) {
                    Some(token) => provider.send_file(&token, &room_id, path),
                    None => Err(CoreError::NotConnected(platform)),
                },
                None => Err(CoreError::NotConnected(platform)),
            },
        },
        Platform::Slack => match s.slack.as_ref() {
            Some(provider) => match s.app.connected::<SlackMark>(Platform::Slack) {
                Some(token) => provider.send_file(&token, &room_id, path),
                None => Err(CoreError::NotConnected(platform)),
            },
            None => Err(CoreError::NotConnected(platform)),
        },
        Platform::Instagram | Platform::Messenger => Err(CoreError::Provider(format!(
            "not supported on {}",
            platform_label(platform)
        ))),
    }
}

/// T-29: outbound typing through the same L4 token gate.
fn send_typing_to(s: &mut Ui, platform: Platform, room_id: RoomId, typing: bool) {
    match platform {
        Platform::Telegram => {
            if let Some(provider) = s.telegram.as_ref()
                && let Some(token) = s.app.connected::<TelegramMark>(Platform::Telegram)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
        Platform::WhatsApp => match s.wa_backend {
            WhatsAppBackend::Native => {
                if let Some(provider) = s.wa_native.as_ref()
                    && let Some(token) =
                        s.app.connected::<provider_whatsapp::WhatsAppMark>(Platform::WhatsApp)
                {
                    let _ = provider.send_typing(&token, &room_id, typing);
                }
            }
            WhatsAppBackend::Sidecar => {
                if let Some(provider) = s.whatsapp.as_ref()
                    && let Some(token) = s.app.connected::<WhatsAppMark>(Platform::WhatsApp)
                {
                    let _ = provider.send_typing(&token, &room_id, typing);
                }
            }
        },
        Platform::Instagram => {
            if let Some(provider) = s.instagram.as_ref()
                && let Some(token) = s.app.connected::<InstagramMark>(Platform::Instagram)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
        Platform::Messenger => {
            if let Some(provider) = s.messenger.as_ref()
                && let Some(token) = s.app.connected::<MessengerMark>(Platform::Messenger)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
        Platform::Slack => {
            if let Some(provider) = s.slack.as_ref()
                && let Some(token) = s.app.connected::<SlackMark>(Platform::Slack)
            {
                let _ = provider.send_typing(&token, &room_id, typing);
            }
        }
    }
}

fn submit_auth(s: &mut Ui) {
    let mut body = s.auth_input.text.trim().to_owned();
    if matches!(s.active, Platform::Instagram | Platform::Messenger) {
        let platform = s.active;
        let state = s.app.auth_state(platform);
        let unsupported = state == AuthState::Error
            && s.auth_detail
                .as_deref()
                .is_some_and(|detail| detail == "unsupported");
        let cookie_mode =
            s.auth_cookie_mode || state == AuthState::WaitingForCookies || unsupported;
        // T-34: validation errors appear only after a submit attempt, next to
        // the field that still needs input.
        if state == AuthState::WaitingForCode {
            if body.is_empty() {
                s.auth_field_error = Some((AuthField::Code, "Enter the 6-digit code."));
                return;
            }
        } else if cookie_mode {
            if body.is_empty() {
                s.auth_field_error = Some((AuthField::Cookies, "Paste the cookie values."));
                return;
            }
        } else {
            if s.auth_user.text.trim().is_empty() {
                s.auth_field_error =
                    Some((AuthField::Username, "Enter your username, email or phone."));
                return;
            }
            if body.is_empty() {
                s.auth_field_error = Some((AuthField::Password, "Enter your password."));
                return;
            }
        }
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
        // T-34: a submitted secret never stays in UI state.
        clear_auth_secrets(s);
        s.auth_detail = None;
        return;
    }
    if s.telegram.is_none() {
        return;
    }
    if body.is_empty() {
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
    clear_auth_secrets(s);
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

/// Colour of a platform status. Purely derived from the status value.
fn status_color(status: PlatformStatus, t: Theme) -> rune::Color {
    match status {
        PlatformStatus::UpToDate => tok::accent(4, true),
        PlatformStatus::Connecting | PlatformStatus::Syncing => tok::accent(3, true),
        PlatformStatus::HistoryMissing => tok::accent(1, true),
        PlatformStatus::Error => tok::accent(2, true),
        // T-27: text_secondary is a readable grey (>4.5:1 on the sidebar);
        // `control_off` (8.5% white) was effectively invisible.
        PlatformStatus::SignedOut => t.text_secondary,
    }
}

/// The label shown under a platform name and in the chat header when it is not
/// up to date. The phase decides the words; the counters only fill the percent.
fn status_text(status: PlatformStatus, sync: Option<chat_core::SyncState>) -> String {
    match status {
        PlatformStatus::SignedOut => String::from("Signed out"),
        PlatformStatus::Connecting => String::from("Connecting…"),
        PlatformStatus::Syncing => sync_percent(sync).map_or_else(
            || String::from("Syncing…"),
            |percent| format!("Syncing {percent}%"),
        ),
        PlatformStatus::UpToDate => String::from("Up to date"),
        PlatformStatus::HistoryMissing => String::from("History not imported"),
        PlatformStatus::Error => String::from("Error"),
    }
}

/// Percent of a sync, when the provider reported a usable total. Never above
/// 100, even if a provider over-reports.
fn sync_percent(sync: Option<chat_core::SyncState>) -> Option<u32> {
    let sync = sync?;
    let total = sync.total().filter(|total| *total > 0)?;
    let percent = u64::from(sync.done()).saturating_mul(100) / u64::from(total);
    Some(u32::try_from(percent).unwrap_or(100).min(100))
}

/// One line that explains the status when the user hovers it.
fn status_tooltip(
    platform: Platform,
    status: PlatformStatus,
    sync: Option<chat_core::SyncState>,
) -> String {
    let name = platform_label(platform);
    match status {
        PlatformStatus::SignedOut => format!("{name}: signed out. Sign in to load chats."),
        PlatformStatus::Connecting => format!("{name}: connecting to the server."),
        PlatformStatus::Syncing => {
            let progress = match sync {
                Some(sync) => match sync.total().filter(|total| *total > 0) {
                    Some(total) => format!("{} of {total}", sync.done()),
                    None => String::from("history"),
                },
                None => String::from("history"),
            };
            format!("{name}: syncing {progress}. New messages keep arriving.")
        }
        PlatformStatus::UpToDate => format!("{name}: connected, everything is up to date."),
        PlatformStatus::HistoryMissing => format!(
            "{name}: linked, but the one-time history import was missed. Re-link to import history."
        ),
        PlatformStatus::Error => {
            format!("{name}: stopped with an error. Click Retry to reconnect.")
        }
    }
}

fn content_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(body) => body.clone(),
        MessageContent::Image { .. } => "[image]".to_owned(),
        MessageContent::File { name, .. } => format!("[file {name}]"),
        MessageContent::Sticker { .. } => "[sticker]".to_owned(),
        MessageContent::Voice { .. } => "[voice message]".to_owned(),
        MessageContent::Unsupported => "[unsupported]".to_owned(),
    }
}
