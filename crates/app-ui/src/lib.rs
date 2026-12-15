//! Phase 1 Rune UI skeleton: platform sidebar, virtualized room list, chat area.
//!
//! Single-owner state: every `AppState` mutation goes through `AppState::reduce`
//! in [`poll`], outside the render pass. [`view`] only borrows `&Ui`.
//! Background mock provider -> bounded tokio mpsc(256) -> poll -> reduce.
//!
//! Lives in a library so `examples/ui_smoke.rs` can render the real [`view`]
//! headless: `run` is the windowed binary, `headless_spec` the provider-free one.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chat_core::{
    AVATAR_TICK_BUDGET, AppAction, AppState, AuthState, AvatarOwner, AvatarQueue, AvatarRef,
    DiskCache, Drafts, EchoDecision, EchoHolds, FetchOutcome, FoldReturnAnchor, FoldView,
    welcome_land_view,
    MediaEvent, MediaFetcher, MediaKey,
    MediaService, MediaSettings, MediaVariant, MessageContent, MessageId, MessageStatus, Platform,
    PlatformStatus, ProviderEvent, Room, RoomId, RoomRecord, Settings, Store, StoreJob, StoreWriter,
    SyncPhase, ThemePreference, UnifiedMessage, WhatsAppBackend, echo_matches_otid, is_live_message,
    notify_decision, notify_on_new_row, notifications_allowed, open_writer,
    own_message_while_shifted, room_record, send_timeout_settle, whatsapp_backend_selection,
    whatsapp_history_missing,
};
use provider_sidecar::{
    AvatarUrlFetcher, InstagramProvider, MessengerProvider, SidecarFetcherHandle, WhatsAppProvider,
};
use provider_slack::SlackProvider;
use provider_telegram::TelegramProvider;
use provider_whatsapp::WhatsAppProvider as NativeWhatsAppProvider;
use rune::{AppSpec, Color, ImageCache, TextEdit, Tray, Tx, Waker, WindowHandle};
use rune_kit::Kit;
use rune_kit::shell::PaneState;
use tokio::sync::mpsc;

pub mod design;

#[cfg(debug_assertions)]
mod demo;

mod auth;
mod composer;
mod conversation;
pub mod media;
mod room_list;
mod settings;
mod shell;
mod tray;

pub use composer::{attachment_retry_check, drop_paste_file, platform_supports_files, sweep_pastes};
pub use conversation::name_color;
pub use conversation::{fold_back, open_room_fold, open_search_fold};
pub use shell::on_key as fold_on_key;
pub use room_list::{clear_search, select_unread_filter};

/// Item 18: smoke-only accessors for private Ui fields.
pub fn fold_search_query(s: &Ui) -> &str {
    &s.search_query
}

pub fn fold_unread_only(s: &Ui) -> bool {
    s.unread_only
}

pub fn fold_set_search_query(s: &mut Ui, query: &str) {
    s.search_query = query.to_owned();
    s.search.text = query.to_owned();
}

pub fn fold_set_expanded(s: &mut Ui, expanded: bool) {
    s.fold_view = if expanded {
        chat_core::FoldView::Expanded
    } else {
        chat_core::FoldView::List
    };
}

pub fn fold_is_expanded(s: &Ui) -> bool {
    s.fold_view == chat_core::FoldView::Expanded
}

/// Item 19 smoke accessors: composer caret byte offset and draft text.
pub fn fold_composer_caret(s: &Ui) -> usize {
    s.composer.range().1
}

pub fn fold_composer_text(s: &Ui) -> &str {
    &s.composer.text
}

pub fn fold_set_composer(s: &mut Ui, text: &str, caret: usize) {
    s.composer.text = text.to_owned();
    s.composer.set_caret(caret);
}

pub fn fold_set_draft(s: &mut Ui, platform: Platform, room: &RoomId, text: &str) {
    s.drafts.set(platform, room, text);
}

pub fn fold_set_draft_with_caret(
    s: &mut Ui,
    platform: Platform,
    room: &RoomId,
    text: &str,
    caret: usize,
) {
    s.drafts.set_with_caret(platform, room, text, caret);
}

pub fn fold_set_chat_search_open(s: &mut Ui, open: bool) {
    s.chat_search_open = open;
}

/// WhatsApp-sign-in smoke accessors: begin a platform sign-in from the
/// current (List/Settings) context, and leave an auth panel via fold-back.
pub fn fold_begin_sign_in(s: &mut Ui, platform: Platform) {
    crate::auth::begin_sign_in(s, platform);
}

/// Smoke-only sign-in landing: the same fold/auth routing as
/// [`fold_begin_sign_in`] without spawning a real provider worker (the
/// headless runtime has no network/session and must stay deterministic).
pub fn fold_begin_sign_in_headless(s: &mut Ui, platform: Platform) {
    s.screen = Screen::Main;
    s.active = platform;
    s.selected = None;
    s.settings_return = None;
    if chat_core::sign_in_lands_expanded(s.app.auth_state(platform) == AuthState::Connected) {
        s.fold_anchor = Some(chat_core::FoldReturnAnchor {
            filter: s.filter,
            query: s.search_query.clone(),
            room_key: None,
            room_cursor: s.room_cursor,
            scroll_offset_rows: s.room_cursor,
        });
        s.fold_view = FoldView::Expanded;
    } else if chat_core::welcome_land_view(s.fold_view == FoldView::Expanded) {
        s.fold_view = FoldView::List;
    }
}

pub fn fold_auth_active(s: &Ui) -> Platform {
    s.active
}

pub fn fold_wa_qr_set(s: &mut Ui, qr: &str) {
    s.wa_qr = Some(qr.to_owned());
}

pub fn fold_set_connected(s: &mut Ui, platform: Platform, connected: bool) {
    s.app.reduce(ProviderEvent::AuthChanged {
        platform,
        state: if connected {
            AuthState::Connected
        } else {
            AuthState::Disconnected
        },
        detail: None,
        flow_id: None,
    });
}

pub fn fold_set_slack_stub(s: &mut Ui) {
    let (tx, _rx) = mpsc::channel::<provider_slack::SlackCommand>(4);
    s.slack = Some(provider_slack::SlackProvider::new(tx));
}

/// Item 20 smoke accessors: open Settings from Main (capturing the return
/// context), leave via Back, and inspect the restored context.
pub fn fold_open_settings(s: &mut Ui) {
    crate::settings::open_settings(s);
}

pub fn fold_settings_back(s: &mut Ui) {
    crate::settings::settings_back(s);
}

pub fn fold_on_settings(s: &Ui) -> bool {
    s.screen == Screen::Settings
}

pub fn fold_screen(s: &Ui) -> Screen {
    s.screen
}

/// Item 20 smoke: the username draft the Meta panel shows.
pub fn fold_auth_username(s: &Ui) -> &str {
    &s.auth_user.text
}

/// Item 20 smoke: set the username draft directly.
pub fn fold_set_auth_username(s: &mut Ui, text: &str) {
    s.auth_user.text = text.to_owned();
}

/// Item 20 smoke: tray/notification activation through the explicit route.
pub fn fold_tray_activate(s: &mut Ui, platform: Platform, room: &RoomId) -> bool {
    crate::tray::tray_activate(s, platform, room)
}

pub fn fold_next_unread_key(s: &Ui) -> Option<(Platform, RoomId)> {
    crate::room_list::next_unread_row(s).map(|key| (key.platform, key.room))
}

/// Item 21 smoke accessor: the appearance knobs the visual-regression matrix
/// drives directly (theme, text zoom, reduced motion) instead of clicking
/// through the Settings surface.
pub fn fold_set_appearance(
    s: &mut Ui,
    theme: ThemePreference,
    text_zoom: u16,
    reduce_motion: bool,
) {
    s.settings.theme = theme;
    s.settings.text_zoom = text_zoom;
    s.settings.reduce_motion = reduce_motion;
}

/// Inbox-preview regression seed: upsert one room, pin it to the top of the
/// inbox and end it on a single message, so the live list renders `text` as
/// that row's preview. The demo seed never carries a multi-line last
/// message; ui_smoke drives the preview law with this.
pub fn fold_seed_preview_room(
    s: &mut Ui,
    platform: Platform,
    room_id: &RoomId,
    name: &str,
    text: &str,
) {
    s.app.reduce(ProviderEvent::RoomUpserted {
        room: Room {
            id: room_id.clone(),
            platform,
            name: name.to_owned(),
        },
    });
    s.pinned_rooms.insert((platform, room_id.clone()));
    let message = UnifiedMessage::new(
        platform,
        room_id.clone(),
        MessageId::new("seed-preview-1"),
        now_ms(),
        false,
        MessageContent::Text(text.to_owned()),
    );
    s.app.reduce(ProviderEvent::MessageReceived { message });
}
pub use media::{album_continues, lightbox_step};
pub use tray::run;

use crate::design::feedback::{ToastDeck, ToastKind, ToastSpec};
use crate::design::theme::Roles;
use crate::design::window::DEFAULT_SIZE;
use auth::{
    AuthContext, AuthField, clear_auth_secrets, focus_auth_input, spawn_slack, spawn_telegram,
    sync_auth_context, welcome_start,
};
use composer::{
    PendingAttachment, PendingSend, ReplyTarget, SEND_TIMEOUT, TYPING_VISIBLE_MS, TypingState,
    fail_platform_pending, fail_send_row, insert_delivered_message, push_otid,
};
use conversation::{
    first_room, first_unread_message, jump_to_latest, load_newer, load_older, open_room,
    resolve_older_fetch,
};
use room_list::{InboxCache, inbox_entries, run_search};
use settings::{purge_demo_rows, save_settings};
use shell::view;
use tray::{publish_unread, show_notifications};

/// Bounded provider -> UI channel (BLUEPRINT 7D: no unbounded channels).
const CHANNEL_CAPACITY: usize = 256;

/// Messages per older-history page (BLUEPRINT 7D).
const HISTORY_PAGE: u32 = 50;

/// Live search runs this long after the last keystroke.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

/// T-36: a poll frame applies at most this many provider events. The rest
/// waits for later frames; none are dropped.
pub const UI_FRAME_EVENT_BUDGET: usize = 128;

/// T-36: a poll frame spends at most this long draining events, so painting
/// and input keep happening during a large import.
pub const UI_FRAME_BUDGET: Duration = Duration::from_millis(8);

/// T-36: during bulk sync the tray/taskbar total and the room list refresh at
/// most this often (coalescing, not per message).
const UNREAD_PUBLISH_INTERVAL: Duration = Duration::from_millis(250);

const ALL_PLATFORMS: [Platform; 5] = [
    Platform::Telegram,
    Platform::WhatsApp,
    Platform::Slack,
    Platform::Instagram,
    Platform::Messenger,
];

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
pub(crate) enum PendingJob {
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
    /// Item 9: a reaction change whose queue push failed; queued on retry.
    Reaction {
        platform: Platform,
        room_id: RoomId,
        message_id: MessageId,
        emoji: String,
        present: bool,
    },
    /// A platform purge whose queue push failed.
    Purge(Platform),
}

/// The outcome of handing a writer job to the queue.
pub(crate) enum JobPlaced {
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
            PendingJob::Reaction {
                platform,
                room_id,
                message_id,
                emoji,
                present,
            } => StoreJob::Reaction {
                platform,
                room_id,
                message_id,
                emoji,
                present,
            },
            PendingJob::Purge(platform) => StoreJob::Purge(platform),
        }
    }
}

/// T-36 FIX: queue one writer job with bounded degradation: queued -> held
/// for the next frame -> settled by the caller. Never blocks.
pub(crate) fn queue_job(s: &Ui, build: impl FnOnce() -> StoreJob) -> JobPlaced {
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

/// Item 9: persist one reaction change — queued behind the message jobs on
/// the writer queue; a full queue holds it; a gone worker settles it
/// synchronously. Same bounded-degradation path as every other job.
pub(crate) fn queue_reaction(
    s: &mut Ui,
    platform: Platform,
    room_id: RoomId,
    message_id: MessageId,
    emoji: String,
    present: bool,
) {
    match queue_job(s, || StoreJob::Reaction {
        platform,
        room_id: room_id.clone(),
        message_id: message_id.clone(),
        emoji: emoji.clone(),
        present,
    }) {
        JobPlaced::Queued => {}
        JobPlaced::Held => s.pending_jobs.push_back(PendingJob::Reaction {
            platform,
            room_id,
            message_id,
            emoji,
            present,
        }),
        JobPlaced::SyncNow => {
            if let Some(store) = s.store.as_ref()
                && let Err(error) =
                    store.toggle_reaction(platform, &room_id, &message_id, &emoji, present)
            {
                let text = format!("store reaction write failed: {error}");
                eprintln!("chatmux: {text}");
                s.store_error = Some(text);
            }
        }
    }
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

pub struct Ui {
    pub(crate) app: AppState,
    pub(crate) screen: Screen,
    /// User settings loaded from `settings.json` in the app data dir.
    pub(crate) settings: Settings,
    pub(crate) data_dir: PathBuf,
    pub(crate) sidecar_dir: PathBuf,
    pub(crate) settings_path: PathBuf,
    /// Platform whose "Remove data" button is waiting for a second press.
    pub(crate) purge_confirm: Option<Platform>,
    pub(crate) composer: TextEdit,
    /// Code / cookie paste for the Meta panels.
    pub(crate) auth_input: TextEdit,
    /// Username or email for the Meta password login.
    pub(crate) auth_user: TextEdit,
    /// The Meta panel is showing the guided cookie import instead of the
    /// username/password form.
    pub(crate) auth_cookie_mode: bool,
    /// T-34: reveal the Meta password field instead of masking it.
    pub(crate) auth_reveal_password: bool,
    /// T-34: a local "empty field" error, set only after a submit attempt.
    pub(crate) auth_field_error: Option<(AuthField, &'static str)>,
    /// T-34: the (platform, state) whose first field already got focus.
    pub(crate) auth_focus_state: Option<(Platform, AuthState)>,
    /// T-34: fingerprint of the sign-in surface (platform, filter, screen).
    /// A platform/screen change zeroizes both fields; an auth-state change
    /// alone keeps the username draft (Item 20, ig-error prefill).
    pub(crate) auth_context: Option<AuthContext>,
    /// Item 20: the Main context Settings returns to (view + selection).
    /// Back/Esc restore it verbatim and never call `open_room`.
    pub(crate) settings_return: Option<(FoldView, Option<(Platform, RoomId)>)>,
    /// Latest Meta challenge/failure detail (`challenge:totp`,
    /// `rate_limited:60`, `unsupported`, ...), shown in the panel.
    pub(crate) auth_detail: Option<String>,
    /// Per-platform wall-clock cooldown after a 429. No submit before it ends.
    pub(crate) meta_cooldown: BTreeMap<Platform, i64>,
    pub(crate) events: mpsc::Receiver<ProviderEvent>,
    pub(crate) events_tx: mpsc::Sender<ProviderEvent>,
    pub(crate) telegram: Option<TelegramProvider>,
    pub(crate) whatsapp: Option<WhatsAppProvider>,
    /// T-49: the native whatsapp-rust worker, when `whatsapp_backend` selects
    /// it. Mutually exclusive with `whatsapp` (the Go sidecar supervisor).
    pub(crate) wa_native: Option<NativeWhatsAppProvider>,
    /// T-50: shared media downloader handle populated by the active native
    /// WhatsApp client, registered with `MediaService` on init.
    pub(crate) wa_fetcher: provider_whatsapp::media::WhatsAppFetcherHandle,
    /// T-49: the resolved WhatsApp backend (env beats the stored setting).
    pub(crate) wa_backend: WhatsAppBackend,
    pub(crate) instagram: Option<InstagramProvider>,
    pub(crate) messenger: Option<MessengerProvider>,
    pub(crate) slack: Option<SlackProvider>,
    /// Latest QR payload from the WhatsApp sidecar (AuthChanged detail).
    pub(crate) wa_qr: Option<String>,
    /// T-33: the device is linked but the one-time HistorySync was missed.
    /// Derived from local WhatsApp rows; never "Up to date" in this state.
    pub(crate) wa_history_missing: bool,
    /// Deadline after a WhatsApp connect before missing-history is decided.
    pub(crate) wa_history_deadline: Option<Instant>,
    /// A real HistorySync chunk was seen this session.
    pub(crate) wa_saw_history: bool,
    pub(crate) store: Option<Store>,
    /// T-36: the batched store writer (its own thread + connection). Bulk
    /// rows and room records go here; the UI never blocks on it.
    pub(crate) store_writer: Option<StoreWriter>,
    /// T-36: bounded-freshness inbox snapshot, used during bulk sync.
    pub(crate) inbox_cache: Option<InboxCache>,
    /// T-36: earliest time the tray/taskbar total may be recomputed during
    /// bulk sync (coalescing, not per message).
    pub(crate) unread_publish_due: Option<Instant>,
    /// T-47: bounded avatar download queue + disk cache worker pool.
    pub(crate) media: Option<MediaService>,
    /// T-31: shared Rune image decoder cache (created in `AppSpec::setup`).
    pub(crate) image_cache: Option<Arc<ImageCache>>,
    /// T-31: user-configured media cache & auto-download preferences.
    pub(crate) media_settings: MediaSettings,
    pub(crate) media_settings_path: PathBuf,
    /// T-31: inline media transfers, decoded images, video/voice players, lightbox.
    pub(crate) media_ui: media::MediaUiState,
    /// T-31: late-bound sidecar fetcher handle for WhatsApp media downloads.
    pub(crate) wa_sidecar_fetcher: SidecarFetcherHandle,
    pub(crate) avatar_queue: AvatarQueue,
    pub(crate) avatar_paths: BTreeMap<(Platform, RoomId), (String, PathBuf)>,
    pub(crate) avatar_inflight: BTreeMap<MediaKey, AvatarOwner>,
    pub(crate) wa_avatar_queried: BTreeSet<RoomId>,
    /// T-36 FIX: writer jobs held while the queue is full. Retried FIFO at
    /// the top of each frame: nothing is dropped, the UI never blocks.
    pub(crate) pending_jobs: VecDeque<PendingJob>,
    /// T-36 FIX (round 3): provider events pruned out of the bounded channel
    /// buffer (purge path). Poll consumes them before fresh events, counted
    /// against the frame budget; other platforms' events are never dropped.
    pub(crate) deferred_events: VecDeque<ProviderEvent>,
    /// Last persistence failure, rendered as a visible notice.
    pub(crate) store_error: Option<String>,
    /// Last auth failure text from the provider, shown in the auth panel.
    pub(crate) auth_error: Option<String>,
    /// Non-error auth progress (e.g. "Opening your browser…").
    pub(crate) slack_auth_detail: Option<String>,
    pub(crate) active: Platform,
    pub(crate) selected: Option<(Platform, RoomId)>,
    /// Item 17: Fold view (list vs expanded room) and its return anchor.
    /// Starts at List; explicit activation only expands.
    pub(crate) fold_view: FoldView,
    pub(crate) fold_anchor: Option<FoldReturnAnchor>,
    /// Sidebar filter: `None` is the unified "All chats" inbox.
    pub(crate) filter: Option<Platform>,
    /// Item 18: `All | Unread` segment over the unified list. `None` (All)
    /// keeps the snapshot order; `Some(true)` narrows to visible-unread rooms.
    pub(crate) unread_only: bool,
    /// Global search box and the page it last loaded.
    pub(crate) search: TextEdit,
    pub(crate) search_query: String,
    pub(crate) search_hits: Vec<UnifiedMessage>,
    pub(crate) search_offset: u32,
    pub(crate) search_done: bool,
    pub(crate) search_error: Option<String>,
    /// When the debounced live search should run.
    pub(crate) search_due: Option<Instant>,
    /// Muted rooms are silent; the tray can flip this while the window is away.
    pub(crate) muted: bool,
    /// Pinned rooms sort to the top of the inbox. Empty outside the demo seed.
    pub(crate) pinned_rooms: BTreeSet<(Platform, RoomId)>,
    /// Per-platform live watermark: app start or the latest connect. Messages
    /// at/after it are live; old sync/replay is backfill and never toasts.
    pub(crate) live_since: BTreeMap<Platform, i64>,
    /// Native window handle, used for the taskbar unread badge.
    pub(crate) window: Option<WindowHandle>,
    /// Owns the tray icon/thread for the app's lifetime.
    pub(crate) tray: Option<Tray>,
    /// Last total pushed to the tray tooltip and taskbar badge.
    pub(crate) last_unread: u32,
    /// Message a search result jumped to, highlighted in the chat.
    pub(crate) highlight: Option<MessageId>,
    /// First unread message captured when the room was opened, for the
    /// "New messages" divider. The badge itself is cleared by `RoomOpened`.
    pub(crate) first_unread: Option<MessageId>,
    /// In-chat search box, toggled from the conversation header.
    pub(crate) chat_search: TextEdit,
    pub(crate) chat_search_open: bool,
    /// Room whose top visible row asked for an older page; loaded by `poll`
    /// off the render path so SQLite never blocks a frame.
    pub(crate) history_wanted: Option<(Platform, RoomId)>,
    /// Room whose bottom visible row asked for the next newer page.
    pub(crate) history_next_wanted: Option<(Platform, RoomId)>,
    /// Older-history provider fetch outstanding (one per room).
    pub(crate) history_older_in_flight: BTreeSet<(Platform, RoomId)>,
    /// Newer-history SQLite page outstanding (separate guard, never blocks up).
    pub(crate) history_newer_in_flight: BTreeSet<(Platform, RoomId)>,
    /// Backstop deadline for an older provider fetch that never answers.
    pub(crate) history_fetch_deadline: BTreeMap<(Platform, RoomId), Instant>,
    /// T-33: on-demand history throttle. Per-room last request and a rolling
    /// minute of request timestamps.
    pub(crate) history_fetch_requested: BTreeMap<(Platform, RoomId), i64>,
    pub(crate) history_fetch_window: Vec<i64>,
    /// Rooms whose SQLite history is exhausted; provider fallback may run.
    pub(crate) history_exhausted: BTreeSet<(Platform, RoomId)>,
    /// Oldest id already requested from the provider, so an unchanged top does
    /// not request the same page again.
    pub(crate) history_fetch_cursor: BTreeMap<(Platform, RoomId), MessageId>,
    /// T-29: per-room composer drafts. Kept across room switches in memory and
    /// persisted to `drafts.json` on quit (settings-free local state).
    pub(crate) drafts: Drafts,
    /// T-29: pending sends, bounded by `PENDING_SEND_CAP`. Cleared on
    /// ack/failure/timeout/disconnect; the cap fails the oldest marker.
    pub(crate) pending_sends: VecDeque<PendingSend>,
    /// T-29: client-side sequence for local send ids (`local-<n>`).
    pub(crate) send_seq: u64,
    /// T-29: the message the composer is replying to (quote bar above it).
    pub(crate) reply_to: Option<ReplyTarget>,
    /// T-29: a file picked for attachment, shown as a chip until sent.
    pub(crate) attachment: Option<PendingAttachment>,
    /// T-29: the emoji picker panel is open.
    pub(crate) emoji_open: bool,
    /// T-29: a file is hovering over the composer (drop highlight).
    pub(crate) drop_hover: bool,
    /// T-29: a transient composer notice ("not supported on X", "too large").
    pub(crate) composer_notice: Option<String>,
    /// T-29: the inbound typing indicator, cleared when it expires.
    pub(crate) typing: Option<TypingState>,
    /// T-29: wall-clock ms of the last outbound typing signal (throttle).
    pub(crate) typing_last: Option<i64>,
    /// T-29: the message whose row is hovered; its Reply control shows.
    pub(crate) hovered: Option<MessageId>,
    /// T-29 review: launch nonce for local send ids (`local-<nonce>-<n>`), so
    /// ids stay unique across restarts.
    pub(crate) launch_nonce: i64,
    /// T-29 review: bounded echo-before-ack buffer.
    pub(crate) echo_holds: EchoHolds,
    /// T-29 review round 2: bounded index of otid -> invented ack id, waiting
    /// for the echo that carries the REAL server id.
    pub(crate) otid_index: VecDeque<(MessageId, MessageId)>,
    /// T-46: collapsible sidebar width/open state (retained for compat;
    /// Item 18's Fold shell drops the SplitView sidebar).
    pub(crate) sidebar_pane: PaneState,
    /// Item 18: the search query came from the titlebar field; Escape then
    /// returns to it filled instead of clearing on the first press.
    pub(crate) search_via_titlebar: bool,
    /// T-46: stacked in-app toast notifications (`T-41`).
    pub(crate) toasts: ToastDeck,
    /// T-46: latest frame timestamp in seconds (passed to `ToastDeck::build`).
    pub(crate) toast_now: f64,
    /// T-46: tracks `(prev_unread, pop_generation)` per room for `chat_fx::unread_badge`.
    pub(crate) unread_pop: BTreeMap<(Platform, RoomId), (u32, u32)>,
    /// T-46: active room row cursor for keyboard roving navigation (`T-44`).
    pub(crate) room_cursor: usize,
    /// T-46: message id whose quick-reaction picker is currently open.
    pub(crate) quick_react_for: Option<MessageId>,
}

fn default_sidebar_pane() -> PaneState {
    PaneState::new(224.0).range(168.0, 320.0)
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
        on_key: Some(shell::on_key),
        ..AppSpec::new("ChatMux", DEFAULT_SIZE, init, view)
    }
}

/// T-29: the quit path: the live composer text becomes its room's draft, and
/// the whole book is written atomically to `drafts.json`.
fn flush_drafts(s: &mut Ui, _tx: &mut Tx) {
    if let Some((platform, room_id)) = s.selected.clone() {
        let text = s.composer.text.trim_end().to_owned();
        let caret = s.composer.range().1.min(text.len());
        s.drafts.set_with_caret(platform, &room_id, &text, caret);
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

/// The same layout with no window: seeded state only, no providers, no store.
/// Renders the main view in `examples/ui_smoke.rs`.
pub fn headless_spec() -> AppSpec<Ui> {
    AppSpec::<Ui> {
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(shell::on_key),
        ..AppSpec::new("ChatMux", DEFAULT_SIZE, headless_init, view)
    }
}

/// The main, Welcome or Settings screen for the headless smoke and snapshots.
pub fn headless_spec_for(screen: Screen) -> AppSpec<Ui> {
    match screen {
        Screen::Main => headless_spec(),
        Screen::Welcome => AppSpec::<Ui> {
            setup: Some(setup),
            poll: Some(poll),
            on_key: Some(shell::on_key),
            ..AppSpec::new("ChatMux", DEFAULT_SIZE, headless_welcome_init, view)
        },
        Screen::Settings => AppSpec::<Ui> {
            setup: Some(setup),
            poll: Some(poll),
            on_key: Some(shell::on_key),
            ..AppSpec::new("ChatMux", DEFAULT_SIZE, headless_settings_init, view)
        },
    }
}

/// T-34: sign-in and unread states for the headless screenshots. Debug-only
/// demo data; release builds fall back to an empty main view.
///
/// T-29 adds the composer states: a multiline draft, the reply-to preview,
/// the Sending/Failed+Retry send rows, and an attachment chip.
/// T-31 adds the media lightbox snapshot.
/// Item 21 adds the Fold surfaces: the unread inbox, the in-place expanded
/// conversation (whose seed ends on the two unsettled sends), the See-all
/// state, the active global search, and the four provider sign-in flows.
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
    Lightbox,
    InboxUnread,
    FoldConversation,
    FoldSeeAll,
    SearchActive,
    TgPhone,
    TgTwoFactor,
    WaQr,
    SlackOauth,
    MetaCookies,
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
        other => AppSpec::<Ui> {
            setup: Some(setup),
            poll: Some(poll),
            on_key: Some(shell::on_key),
            ..AppSpec::new("ChatMux", DEFAULT_SIZE, snap_init(other), view)
        },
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
        SnapScreen::Lightbox => headless_lightbox_init,
        // Item 21: the expanded conversation and the send-state snapshot are
        // the same surface — the demo seed ends the room on its two unsettled
        // sends, so the stick-bottom history renders them on screen.
        SnapScreen::FoldConversation | SnapScreen::SendStates => headless_conversation_init,
        SnapScreen::InboxUnread => headless_inbox_unread_init,
        SnapScreen::FoldSeeAll => headless_fold_see_all_init,
        SnapScreen::SearchActive => headless_search_active_init,
        SnapScreen::TgPhone => headless_tg_phone_init,
        SnapScreen::TgTwoFactor => headless_tg_2fa_init,
        SnapScreen::WaQr => headless_wa_qr_init,
        SnapScreen::SlackOauth => headless_slack_oauth_init,
        SnapScreen::MetaCookies => headless_meta_cookies_init,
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

fn headless_tg_phone_init() -> Ui {
    headless_snap_init(SnapScreen::TgPhone)
}

fn headless_tg_2fa_init() -> Ui {
    headless_snap_init(SnapScreen::TgTwoFactor)
}

fn headless_wa_qr_init() -> Ui {
    headless_snap_init(SnapScreen::WaQr)
}

fn headless_slack_oauth_init() -> Ui {
    headless_snap_init(SnapScreen::SlackOauth)
}

fn headless_meta_cookies_init() -> Ui {
    headless_snap_init(SnapScreen::MetaCookies)
}

/// Item 21: the unified inbox narrowed to visible-unread rooms (the Unread
/// segment). The seeded List view otherwise; the read tg-team drops out.
fn headless_inbox_unread_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Main;
    ui.unread_only = true;
    ui
}

/// Item 21: the in-place expanded conversation on the seeded room. The demo
/// seed ends that room on its two unsettled sends (Sending, Failed+Retry), so
/// the stick-bottom history renders them on screen at every viewport.
fn headless_conversation_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Main;
    ui.fold_view = FoldView::Expanded;
    ui
}

/// Item 21: the See-all-chats state — every other room read, so the named
/// Next row gives way to "See all chats".
fn headless_fold_see_all_init() -> Ui {
    let mut ui = headless_conversation_init();
    let others: Vec<(Platform, RoomId)> = ui
        .app
        .rooms()
        .map(|room| (room.platform, room.id.clone()))
        .collect();
    for (platform, room_id) in others {
        ui.app.reduce(AppAction::RoomOpened { platform, room_id });
    }
    ui
}

/// Item 21: the active global search — the query, its two seeded result rows
/// (a message hit and a file hit from the same room) and the list replaced by
/// the results surface.
fn headless_search_active_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Main;
    ui.fold_view = FoldView::List;
    ui.search_query = String::from("checklist");
    ui.search.text = String::from("checklist");
    ui.search_done = true;
    if let Some(state) = ui.app.room(Platform::Telegram, &RoomId::new("tg-team")) {
        for hit_id in ["demo-tg-team-3", "demo-tg-team-4"] {
            if let Some(hit) = state.messages().find(|msg| msg.id().as_str() == hit_id) {
                ui.search_hits.push(hit.clone());
            }
        }
    }
    ui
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

/// T-31: the full-size lightbox open on a demo image.
fn headless_lightbox_init() -> Ui {
    let mut ui = headless_init();
    ui.screen = Screen::Main;
    #[cfg(debug_assertions)]
    if let Some((platform, room_id)) = ui.selected.clone()
        && let Some(room) = ui.app.room(platform, &room_id)
        && let Some(first_image) = room.messages().find(|msg| media::is_visual_media(msg))
    {
        let target_id = first_image.id().clone();
        let mut items = Vec::new();
        for msg in room.messages() {
            if !media::is_visual_media(msg) {
                continue;
            }
            let key = msg
                .media()
                .map(|m| m.key(MediaVariant::Full))
                .or_else(|| Some(MediaKey::new(msg.platform(), msg.id(), MediaVariant::Full)));
            let display_name = msg
                .media()
                .and_then(|m| m.file_name.clone())
                .unwrap_or_else(|| String::from("photo.png"));
            items.push(media::LightboxItem {
                message_id: msg.id().clone(),
                media: msg.media().cloned(),
                key,
                display_name,
                caption: media::message_media_caption(msg).map(str::to_owned),
            });
        }
        if let Some(index) = items.iter().position(|item| item.message_id == target_id) {
            ui.media_ui.lightbox = Some(media::LightboxState { items, index });
        }
    }
    ui
}

fn headless_snap_init(snap: SnapScreen) -> Ui {
    let mut ui = headless_init();
    #[cfg(debug_assertions)]
    {
        ui.screen = Screen::Main;
        match snap {
            SnapScreen::IgSignIn => set_auth_snap(
                &mut ui,
                Platform::Instagram,
                AuthState::WaitingForUsername,
                None,
            ),
            SnapScreen::IgError => {
                set_auth_snap(&mut ui, Platform::Instagram, AuthState::Error, Some("wrong_password"));
                ui.auth_user.text = String::from("ada@example.com");
            }
            SnapScreen::IgTwoFactor => set_auth_snap(
                &mut ui,
                Platform::Instagram,
                AuthState::WaitingForCode,
                Some("challenge:totp"),
            ),
            SnapScreen::MsgSignIn => set_auth_snap(
                &mut ui,
                Platform::Messenger,
                AuthState::WaitingForUsername,
                None,
            ),
            // Item 21: the provider sign-in flows, each on its real phase.
            SnapScreen::TgPhone => {
                set_auth_snap(&mut ui, Platform::Telegram, AuthState::WaitingForPhone, None);
            }
            SnapScreen::TgTwoFactor => {
                set_auth_snap(&mut ui, Platform::Telegram, AuthState::WaitingForPassword, None);
            }
            SnapScreen::WaQr => {
                set_auth_snap(&mut ui, Platform::WhatsApp, AuthState::WaitingForQr, None);
                // The QR payload rides AuthChanged.detail through `poll`, which
                // a snap never runs: seed the on-screen code directly.
                ui.wa_qr = Some(String::from("8@ChatMux-demo-pairing"));
            }
            SnapScreen::SlackOauth => {
                set_auth_snap(&mut ui, Platform::Slack, AuthState::Disconnected, None);
            }
            SnapScreen::MetaCookies => {
                // The cookie phase is its own auth state: `meta_auth_area`
                // shows the cookie shell (and the password toggle back) only
                // under WaitingForCookies, or Error with the mode flipped.
                set_auth_snap(&mut ui, Platform::Instagram, AuthState::WaitingForCookies, None);
            }
            SnapScreen::LargeUnread => {
                let room_id = RoomId::new("tg-news");
                ui.app.reduce(ProviderEvent::RoomUpserted {
                    room: chat_core::Room {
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
            // The other snaps build their own state above.
            _ => {}
        }
    }
    let _ = snap;
    ui
}

#[cfg(debug_assertions)]
fn set_auth_snap(ui: &mut Ui, platform: Platform, state: AuthState, detail: Option<&str>) {
    ui.active = platform;
    ui.selected = None;
    ui.filter = Some(platform);
    // Item 21: the sign-in panel mounts inside the Expanded conversation (the
    // Fold `chat_area`); a List snap would show the room list instead.
    ui.fold_view = FoldView::Expanded;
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
        settings_return: None,
        auth_detail: None,
        meta_cooldown: BTreeMap::new(),
        events,
        events_tx,
        telegram: None,
        whatsapp: None,
        wa_native: None,
        wa_fetcher: provider_whatsapp::media::WhatsAppFetcherHandle::new(),
        wa_backend: WhatsAppBackend::default(),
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
        image_cache: None,
        media_settings: MediaSettings::default(),
        media_settings_path: PathBuf::from(".chatmux").join("media.json"),
        media_ui: demo_media_ui(),
        wa_sidecar_fetcher: SidecarFetcherHandle::new(),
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
        fold_view: FoldView::List,
        fold_anchor: None,
        filter: None,
        unread_only: false,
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
        sidebar_pane: default_sidebar_pane(),
        search_via_titlebar: false,
        toasts: ToastDeck::new(),
        toast_now: 0.0,
        unread_pop: BTreeMap::new(),
        room_cursor: 0,
        quick_react_for: None,
    }
}

fn setup(s: &mut Ui, waker: Waker) {
    let _ = WAKER.set(waker.clone());
    s.image_cache = Some(Arc::new(ImageCache::new(waker)));
    media::seed_demo_media_images(s);
    media::decode_inline_thumbnails(s);
}

/// Drains provider events and applies them through the single reducer. Runs
/// between frames, never inside `view`.
fn poll(s: &mut Ui, now: f64, tx: &mut Tx) -> bool {
    sync_auth_context(s);
    let mut changed = false;
    s.toast_now = now;
    if s.toasts.tick(now) {
        changed = true;
    }
    // T-36: writer failures stay visible.
    if let Some(writer) = s.store_writer.as_mut() {
        for error in writer.drain_errors() {
            s.toasts
                .show(ToastSpec::new(ToastKind::Error, format!("Storage error: {error}")), now);
            s.store_error = Some(error);
            changed = true;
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
                PendingJob::Reaction {
                    platform,
                    room_id,
                    message_id,
                    emoji,
                    present,
                } => {
                    match queue_job(s, || StoreJob::Reaction {
                        platform,
                        room_id: room_id.clone(),
                        message_id: message_id.clone(),
                        emoji: emoji.clone(),
                        present,
                    }) {
                        JobPlaced::Queued => {}
                        JobPlaced::Held => {
                            s.pending_jobs.push_front(PendingJob::Reaction {
                                platform,
                                room_id,
                                message_id,
                                emoji,
                                present,
                            });
                            frame_done = true;
                        }
                        JobPlaced::SyncNow => {
                            if let Some(store) = s.store.as_ref()
                                && let Err(error) =
                                    store.toggle_reaction(platform, &room_id, &message_id, &emoji, present)
                            {
                                let text = format!("store reaction write failed: {error}");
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
                if held_real.is_none()
                    && let Some(otid) = otid.as_ref()
                {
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
        // Item 9: a remote reaction change persists to SQLite even when the
        // row sits outside the RAM window: a writer job, ordered behind the
        // message jobs on the same queue.
        if let ProviderEvent::ReactionChanged {
            platform,
            room_id,
            message_id,
            emoji,
            present,
        } = &event
        {
            queue_reaction(
                s,
                *platform,
                room_id.clone(),
                message_id.clone(),
                emoji.clone(),
                *present,
            );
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
            phase: SyncPhase::Syncing,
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
                        // Item 20: straight into Chats, never an expanded room.
                        if welcome_land_view(s.fold_view == FoldView::Expanded) {
                            s.fold_view = FoldView::List;
                        }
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
            // The username draft is kept (Item 20): a failed attempt on the
            // same platform stays editable instead of zeroizing the prefill.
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
                unread_only: s.unread_only,
                due: Instant::now() + UNREAD_PUBLISH_INTERVAL,
                entries: inbox_entries(s),
            });
        }
    } else {
        publish_unread(s);
        s.unread_publish_due = None;
        s.inbox_cache = None;
    }
    update_unread_pop(s);
    changed = drain_media_events(s) || changed;
    media::decode_inline_thumbnails(s);
    changed = media::poll_players_and_zoom(s, now, tx) || changed;
    tick_avatars(s);
    changed
}

fn drain_media_events(s: &mut Ui) -> bool {
    let mut events = Vec::new();
    if let Some(media) = s.media.as_mut() {
        while let Some(event) = media.try_recv() {
            events.push(event);
        }
    }
    let mut changed = false;
    for event in events {
        match event {
            MediaEvent::Ready { key, path } => {
                if key.variant == MediaVariant::Avatar {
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
                } else {
                    changed = media::handle_media_event_for_chat(
                        s,
                        &key,
                        media::ChatMediaUpdate::Ready(path),
                    ) || changed;
                }
            }
            MediaEvent::Failed { key, reason } => {
                if key.variant == MediaVariant::Avatar {
                    if let Some(owner) = s.avatar_inflight.remove(&key)
                        && s.app
                            .avatar(owner.platform, &owner.room)
                            .is_some_and(|current| current.version == owner.version)
                    {
                        s.avatar_queue.mark_failed(&owner);
                        changed = true;
                    }
                } else {
                    changed = media::handle_media_event_for_chat(
                        s,
                        &key,
                        media::ChatMediaUpdate::Failed(reason),
                    ) || changed;
                }
            }
            MediaEvent::Cancelled { key } => {
                if key.variant == MediaVariant::Avatar {
                    if let Some(owner) = s.avatar_inflight.remove(&key)
                        && s.app
                            .avatar(owner.platform, &owner.room)
                            .is_some_and(|current| current.version == owner.version)
                    {
                        s.avatar_queue.mark_failed(&owner);
                        changed = true;
                    }
                } else {
                    changed = media::handle_media_event_for_chat(
                        s,
                        &key,
                        media::ChatMediaUpdate::Cancelled,
                    ) || changed;
                }
            }
            MediaEvent::Progress { key, done, total } => {
                if key.variant != MediaVariant::Avatar {
                    changed = media::handle_media_event_for_chat(
                        s,
                        &key,
                        media::ChatMediaUpdate::Progress { done, total },
                    ) || changed;
                }
            }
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

fn update_unread_pop(s: &mut Ui) {
    let rooms: Vec<(Platform, RoomId, u32)> = s
        .app
        .rooms()
        .filter_map(|room| {
            let unread = s
                .app
                .room(room.platform, &room.id)
                .map_or(0, chat_core::RoomState::unread_count);
            (unread > 0).then(|| (room.platform, room.id.clone(), unread))
        })
        .collect();
    for (platform, room_id, unread) in rooms {
        let key = (platform, room_id);
        match s.unread_pop.get_mut(&key) {
            Some((prev, held)) => {
                if crate::design::chat_fx::badge_replays(*prev, unread) {
                    *held = held.saturating_add(1);
                }
                *prev = unread;
            }
            None => {
                s.unread_pop.insert(key, (unread, 1));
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

    let media_settings_path = data_dir.join("media.json");
    let media_settings = MediaSettings::load(&media_settings_path);
    let media_cap = media_settings.cache_limit_bytes();
    let mut fetchers: BTreeMap<Platform, Arc<dyn MediaFetcher>> = BTreeMap::new();
    if let Some(tg) = telegram.as_ref() {
        fetchers.insert(Platform::Telegram, tg.fetcher());
    }
    if let Some(sl) = slack.as_ref() {
        fetchers.insert(Platform::Slack, sl.fetcher());
    }
    let url_fetcher: Arc<dyn MediaFetcher> = Arc::new(AvatarUrlFetcher);
    let wa_fetcher = provider_whatsapp::media::WhatsAppFetcherHandle::new();
    let wa_sidecar_fetcher = SidecarFetcherHandle::new();
    match wa_backend {
        WhatsAppBackend::Native => {
            fetchers.insert(Platform::WhatsApp, Arc::new(wa_fetcher.clone()));
        }
        WhatsAppBackend::Sidecar => {
            fetchers.insert(Platform::WhatsApp, Arc::new(wa_sidecar_fetcher.clone()));
        }
    }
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
        settings_return: None,
        auth_detail: None,
        meta_cooldown: BTreeMap::new(),
        events: event_rx,
        events_tx: event_tx,
        telegram,
        whatsapp: None,
        wa_native: None,
        wa_fetcher,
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
        image_cache: None,
        media_settings,
        media_settings_path,
        media_ui: media::MediaUiState::default(),
        wa_sidecar_fetcher,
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
        fold_view: FoldView::List,
        fold_anchor: None,
        filter: None,
        unread_only: false,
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
        sidebar_pane: default_sidebar_pane(),
        search_via_titlebar: false,
        toasts: ToastDeck::new(),
        toast_now: 0.0,
        unread_pop: BTreeMap::new(),
        room_cursor: 0,
        quick_react_for: None,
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

/// The platform a held writer job belongs to.
pub(crate) fn held_job_platform(job: &PendingJob) -> Platform {
    match job {
        PendingJob::Message(message) => message.platform(),
        PendingJob::Room(record) => record.platform,
        PendingJob::Contact { platform, .. } => *platform,
        PendingJob::Avatar { platform, .. } => *platform,
        PendingJob::Status(platform, ..) => *platform,
        PendingJob::Reaction { platform, .. } => *platform,
        PendingJob::Purge(platform) => *platform,
    }
}

/// T-36 FIX (round 2): prune one platform's buffered work — held jobs,
/// deferred events and channel events — before the purge job is queued, so
/// nothing re-inserts rows after it.
pub(crate) fn prune_buffered_events(s: &mut Ui, platform: Platform) {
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

pub(crate) fn remove_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!("chatmux: cannot remove {}: {error}", path.display()),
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
pub(crate) fn app_data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(".chatmux"))
        .join("ChatMux")
}

/// The sidecar's data dir, matching `provider-sidecar`'s `directories` choice.
pub(crate) fn sidecar_data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "ChatMux")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .unwrap_or_else(app_data_dir)
}

pub(crate) fn now_ms() -> i64 {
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

fn demo_media_ui() -> media::MediaUiState {
    #[cfg(debug_assertions)]
    {
        demo::demo_media_ui()
    }
    #[cfg(not(debug_assertions))]
    {
        media::MediaUiState::default()
    }
}

// ---------------------------------------------------------------------------
// Small display helpers
// ---------------------------------------------------------------------------

pub(crate) fn platform_label(platform: Platform) -> &'static str {
    match platform {
        Platform::Telegram => "Telegram",
        Platform::WhatsApp => "WhatsApp",
        Platform::Instagram => "Instagram",
        Platform::Messenger => "Messenger",
        Platform::Slack => "Slack",
    }
}

/// Colour of a platform status. Purely derived from the status value.
pub(crate) fn status_color(status: PlatformStatus, roles: &Roles, kit: &Kit) -> Color {
    match status {
        PlatformStatus::UpToDate => roles.success,
        PlatformStatus::Connecting | PlatformStatus::Syncing => roles.warn,
        PlatformStatus::HistoryMissing => roles.warn,
        PlatformStatus::Error => roles.danger,
        PlatformStatus::SignedOut => kit.c.text_muted,
    }
}

/// The label shown under a platform name and in the chat header when it is not
/// up to date. The phase decides the words; the counters only fill the percent.
pub(crate) fn status_text(status: PlatformStatus, sync: Option<chat_core::SyncState>) -> String {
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
pub(crate) fn status_tooltip(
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

pub(crate) fn content_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(body) => body.clone(),
        MessageContent::Image { .. } => "[image]".to_owned(),
        MessageContent::File { name, .. } => format!("[file {name}]"),
        MessageContent::Sticker { .. } => "[sticker]".to_owned(),
        MessageContent::Voice { .. } => "[voice message]".to_owned(),
        MessageContent::Unsupported => "[unsupported]".to_owned(),
    }
}
