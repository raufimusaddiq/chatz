#![deny(unsafe_code)]

//! ChatProvider implementations on top of the `wa-sidecar` Go process, which
//! serves WhatsApp, Instagram and Messenger (BLUEPRINT 8C). The binary name
//! predates the extra platforms; keeping it avoids churning distribution paths.
//!
//! Each platform gets its own supervisor thread and OS process ([spawn] for
//! WhatsApp, [spawn_instagram], [spawn_messenger]), so a crash of one never
//! touches the others (L5). The sidecar is spawned lazily (the caller only calls
//! `spawn*` when the platform is activated), with `CREATE_NO_WINDOW` on Windows,
//! a Job Object with `KILL_ON_JOB_CLOSE`, `PR_SET_PDEATHSIG` + its own process
//! group on Linux, and the Go stdin-EOF watchdog on every OS.
//!
//! If the process exits, the supervisor emits
//! `ProviderEvent::SidecarCrashed { platform }` and restarts it with a capped
//! exponential backoff. chat-core's L5 reducer then moves only that platform's
//! auth slot to `Disconnected`; the other providers and the UI are untouched.
//!
//! Instagram and Messenger support a native username/password login with 2FA,
//! plus a guided cookie import fallback (no QR). Confirmed cookies are persisted
//! by [`cookies`] with the shared `session-crypto` at-rest scheme; passwords and
//! codes are one-shot [`chat_core::Secret`]s and are never stored.
//!
//! Distribution (T-16, BLUEPRINT 8C.4): release builds embed the per-OS Go
//! binary in `app-ui` and hand it here through [`SidecarConfig::resolve_embedded`].
//! It is extracted to `<data_local_dir>/ChatMux/bin` on first use and its sha256
//! is checked before every spawn; a mismatch re-extracts. A debug build may
//! instead run a developer-built sidecar found by `find_binary`
//! (`CHATMUX_SIDECAR`, next to the executable, `sidecar-go/`, `target/debug/`).
//! The data directory comes from the `directories` crate, never a hard-coded
//! path.

pub mod binary;
pub mod cookies;
pub mod ipc;
pub mod logs;
pub mod media;
pub use media::{AvatarUrlFetcher, SidecarFetcherHandle};

#[cfg(target_os = "linux")]
mod linux_job;
#[cfg(windows)]
mod win32_job;

use std::ffi::OsString;
use std::io::BufReader;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chat_core::{
    AuthState, ChatProvider, ConnectedToken, CookieJar, CoreError, MessageId, Platform,
    ProviderEvent, RoomId, SidecarCommand, SyncPhase,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;

use ipc::IpcReader;

/// Bounded UI <- supervisor and UI -> supervisor channel depth (BLUEPRINT 7D).
pub const CHANNEL_CAPACITY: usize = 256;

/// Wakes the UI event loop after an event is queued.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Marker for the WhatsApp platform capability token.
#[derive(Debug, Clone, Copy)]
pub struct WhatsAppMark;

/// Marker for the Instagram platform capability token.
#[derive(Debug, Clone, Copy)]
pub struct InstagramMark;

/// Marker for the Facebook Messenger platform capability token.
#[derive(Debug, Clone, Copy)]
pub struct MessengerMark;

/// One supervised OS process per platform (L5). The mark picks the
/// `ConnectedToken` capability and the wire platform name.
pub trait PlatformMark: 'static + Clone + std::fmt::Debug {
    const PLATFORM: Platform;
    /// Item 9: whether this platform's sidecar protocol can send/receive
    /// message emoji reactions. The UI checks this before dispatching, so an
    /// unsupported platform reports instead of silently doing nothing.
    const SUPPORTS_REACTIONS: bool = false;
}

impl PlatformMark for WhatsAppMark {
    const PLATFORM: Platform = Platform::WhatsApp;
    /// whatsmeow has reactions (BuildReaction / DecryptReaction).
    const SUPPORTS_REACTIONS: bool = true;
}

impl PlatformMark for InstagramMark {
    const PLATFORM: Platform = Platform::Instagram;
}

impl PlatformMark for MessengerMark {
    const PLATFORM: Platform = Platform::Messenger;
}

/// Mirrors `SidecarPhase` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarPhase {
    Running,
    Backoff,
    Stopped,
}

/// Mirrors `SidecarSignal` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarSignal {
    Crash,
    Restart,
    Stop,
}

/// Mirrors `phase_transition` in `spec/LAWS.bend`. A stopped supervisor is
/// terminal: no signal can revive it.
///
/// LAW: crash_from_running_enters_backoff
/// LAW: crash_after_stop_stays_stopped
/// LAW: restart_returns_running
/// LAW: stop_from_running_is_terminal
/// LAW: stop_from_backoff_is_terminal
/// LAW: ig_restart_returns_running
/// LAW: ig_stop_is_terminal
pub fn phase_transition(phase: SidecarPhase, signal: SidecarSignal) -> SidecarPhase {
    match phase {
        SidecarPhase::Stopped => SidecarPhase::Stopped,
        SidecarPhase::Running | SidecarPhase::Backoff => match signal {
            SidecarSignal::Crash => SidecarPhase::Backoff,
            SidecarSignal::Restart => SidecarPhase::Running,
            SidecarSignal::Stop => SidecarPhase::Stopped,
        },
    }
}

/// Mirrors `phase_allows_spawn` in `spec/LAWS.bend`.
///
/// LAW: stopped_cannot_spawn
/// LAW: backoff_may_spawn
pub fn phase_allows_spawn(phase: SidecarPhase) -> bool {
    !matches!(phase, SidecarPhase::Stopped)
}

/// Mirrors `should_attach` in `spec/LAWS.bend`: only a missing provider or a
/// stopped one needs a fresh supervisor. Running/Backoff already have one.
///
/// LAW: attach_after_stop
/// LAW: no_attach_while_running
/// LAW: no_attach_while_backoff
pub fn should_attach(phase: Option<SidecarPhase>) -> bool {
    match phase {
        None => true,
        Some(phase) => matches!(phase, SidecarPhase::Stopped),
    }
}

/// L5: a supervisor owns exactly one platform, so an event tagged with any
/// other platform is dropped instead of being mapped through the wrong auth
/// transition. Mirrors `event_platform_allowed` in `spec/LAWS.bend`.
///
/// LAW: sidecar_event_platform_scoped
/// LAW: sidecar_event_platform_matches
pub fn event_platform_allowed(owner: Platform, event: Platform) -> bool {
    owner == event
}

/// Mirrors `WaAuthSignal` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhatsAppAuthSignal {
    QrWait,
    PairOk,
    RestoredOk,
    WaError,
    WaOffline,
}

/// Mirrors `wa_auth_transition` in `spec/LAWS.bend`. Connected is only
/// reachable through PairOk (QR pairing) or RestoredOk (stored session).
///
/// LAW: wa_pair_connects
/// LAW: wa_restored_connects_from_disconnected
/// LAW: wa_restored_connects_from_waiting
/// LAW: wa_qr_waits_after_restart
/// LAW: wa_crash_disconnects
/// LAW: wa_qr_never_connects
/// LAW: wa_error_blocks_send
/// LAW: wa_crash_blocks_send
/// LAW: wa_connected_not_from_qr
pub fn whatsapp_auth_transition(_prev: AuthState, signal: WhatsAppAuthSignal) -> AuthState {
    match signal {
        WhatsAppAuthSignal::QrWait => AuthState::WaitingForQr,
        WhatsAppAuthSignal::PairOk | WhatsAppAuthSignal::RestoredOk => AuthState::Connected,
        WhatsAppAuthSignal::WaError => AuthState::Error,
        WhatsAppAuthSignal::WaOffline => AuthState::Disconnected,
    }
}

/// Mirrors `IgAuthSignal` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstagramAuthSignal {
    NoCookies,
    CookiesOk,
    Rejected,
    Offline,
}

/// Mirrors `ig_auth_transition` in `spec/LAWS.bend`. Instagram logs in with
/// pasted cookies: no cookies waits, a confirmed cookie login is the only path
/// to Connected, a rejected set is Error, and a crash is Disconnected.
///
/// LAW: ig_no_cookies_waits
/// LAW: ig_no_cookies_never_connect
/// LAW: ig_cookies_connect
/// LAW: ig_rejected_blocks_send
/// LAW: ig_crash_disconnects
/// LAW: ig_crash_blocks_send
pub fn instagram_auth_transition(_prev: AuthState, signal: InstagramAuthSignal) -> AuthState {
    match signal {
        InstagramAuthSignal::NoCookies => AuthState::WaitingForCookies,
        InstagramAuthSignal::CookiesOk => AuthState::Connected,
        InstagramAuthSignal::Rejected => AuthState::Error,
        InstagramAuthSignal::Offline => AuthState::Disconnected,
    }
}

/// Mirrors `MetaChallenge` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaChallenge {
    Password,
    Totp,
    Sms,
    Whatsapp,
    Email,
    Approve,
    Cookies,
}

/// Mirrors `MetaFailure` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaFailure {
    BadCredentials,
    RateLimited,
    Unsupported,
    Network,
    Timeout,
}

/// Mirrors `MetaLoginState` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaLoginState {
    Idle,
    Submitting,
    Challenge(MetaChallenge),
    Connected,
    Failed(MetaFailure),
}

/// Mirrors `MetaLoginSignal` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetaLoginSignal {
    Prompt,
    Ask,
    Submit,
    Restart,
    Challenge(MetaChallenge),
    Ok,
    Bad,
    Rate,
    Unsupported,
    Offline,
    Timeout,
}

/// Mirrors `meta_login_transition` in `spec/LAWS.bend`. A failed login only
/// leaves the failure on an explicit `Ask`/`Submit` (a fresh user action);
/// `Ok` from Idle is ignored, so a stray event cannot connect.
///
/// LAW: meta_prompt_waits
/// LAW: meta_ask_submits
/// LAW: meta_ok_connects
/// LAW: meta_code_challenges
/// LAW: meta_bad_fails
/// LAW: meta_rate_fails
/// LAW: meta_unsupported_fails
/// LAW: meta_connected_ignores_events
/// LAW: meta_restart_starts_login
/// LAW: meta_restart_from_idle_submits
/// LAW: meta_ok_connects_from_idle
/// LAW: meta_cookie_rejection_fails
/// LAW: meta_timeout_fails
/// LAW: meta_timeout_never_connects
/// LAW: meta_failure_needs_attempt
pub fn meta_login_transition(current: MetaLoginState, signal: MetaLoginSignal) -> MetaLoginState {
    match current {
        MetaLoginState::Connected => match signal {
            MetaLoginSignal::Restart => MetaLoginState::Submitting,
            _ => MetaLoginState::Connected,
        },
        MetaLoginState::Idle => match signal {
            MetaLoginSignal::Prompt => MetaLoginState::Idle,
            MetaLoginSignal::Ask | MetaLoginSignal::Submit | MetaLoginSignal::Restart => {
                MetaLoginState::Submitting
            }
            MetaLoginSignal::Ok => MetaLoginState::Connected,
            MetaLoginSignal::Bad => MetaLoginState::Failed(MetaFailure::BadCredentials),
            MetaLoginSignal::Rate => MetaLoginState::Failed(MetaFailure::RateLimited),
            MetaLoginSignal::Unsupported => MetaLoginState::Failed(MetaFailure::Unsupported),
            MetaLoginSignal::Offline => MetaLoginState::Failed(MetaFailure::Network),
            MetaLoginSignal::Timeout => MetaLoginState::Failed(MetaFailure::Timeout),
            _ => current,
        },
        MetaLoginState::Submitting => match signal {
            MetaLoginSignal::Prompt => MetaLoginState::Submitting,
            MetaLoginSignal::Restart => MetaLoginState::Submitting,
            MetaLoginSignal::Ask | MetaLoginSignal::Submit => MetaLoginState::Submitting,
            MetaLoginSignal::Challenge(challenge) => MetaLoginState::Challenge(challenge),
            MetaLoginSignal::Ok => MetaLoginState::Connected,
            MetaLoginSignal::Bad => MetaLoginState::Failed(MetaFailure::BadCredentials),
            MetaLoginSignal::Rate => MetaLoginState::Failed(MetaFailure::RateLimited),
            MetaLoginSignal::Unsupported => MetaLoginState::Failed(MetaFailure::Unsupported),
            MetaLoginSignal::Offline => MetaLoginState::Failed(MetaFailure::Network),
            MetaLoginSignal::Timeout => MetaLoginState::Failed(MetaFailure::Timeout),
        },
        MetaLoginState::Challenge(challenge) => match signal {
            MetaLoginSignal::Prompt => MetaLoginState::Challenge(challenge),
            MetaLoginSignal::Restart => MetaLoginState::Submitting,
            MetaLoginSignal::Ask | MetaLoginSignal::Submit => MetaLoginState::Submitting,
            MetaLoginSignal::Challenge(next) => MetaLoginState::Challenge(next),
            MetaLoginSignal::Ok => MetaLoginState::Connected,
            MetaLoginSignal::Bad => MetaLoginState::Failed(MetaFailure::BadCredentials),
            MetaLoginSignal::Rate => MetaLoginState::Failed(MetaFailure::RateLimited),
            MetaLoginSignal::Unsupported => MetaLoginState::Failed(MetaFailure::Unsupported),
            MetaLoginSignal::Offline => MetaLoginState::Failed(MetaFailure::Network),
            MetaLoginSignal::Timeout => MetaLoginState::Failed(MetaFailure::Timeout),
        },
        MetaLoginState::Failed(_) => match signal {
            MetaLoginSignal::Ask | MetaLoginSignal::Submit | MetaLoginSignal::Restart => {
                MetaLoginState::Submitting
            }
            MetaLoginSignal::Ok => MetaLoginState::Connected,
            MetaLoginSignal::Offline => MetaLoginState::Failed(MetaFailure::Network),
            MetaLoginSignal::Timeout => MetaLoginState::Failed(MetaFailure::Timeout),
            _ => current,
        },
    }
}

/// Mirrors `meta_ui_state` in `spec/LAWS.bend`.
///
/// LAW: meta_ui_never_connects_early
/// LAW: meta_ui_failed_is_error
/// LAW: meta_ui_totp_asks_code
/// LAW: meta_ui_cookie_fallback
pub fn meta_ui_state(state: MetaLoginState) -> AuthState {
    match state {
        MetaLoginState::Idle => AuthState::WaitingForUsername,
        MetaLoginState::Submitting => AuthState::Submitting,
        MetaLoginState::Challenge(challenge) => match challenge {
            MetaChallenge::Password => AuthState::WaitingForPassword,
            MetaChallenge::Cookies => AuthState::WaitingForCookies,
            MetaChallenge::Totp
            | MetaChallenge::Sms
            | MetaChallenge::Whatsapp
            | MetaChallenge::Email
            | MetaChallenge::Approve => AuthState::WaitingForCode,
        },
        MetaLoginState::Connected => AuthState::Connected,
        MetaLoginState::Failed(_) => AuthState::Error,
    }
}

/// A Meta sidecar crash is a Disconnected event (L5), not a login failure.
/// Mirrors `meta_offline_state`.
///
/// LAW: meta_crash_disconnects
pub fn meta_offline_state() -> AuthState {
    AuthState::Disconnected
}

fn meta_challenge(detail: Option<&str>) -> MetaChallenge {
    let name = detail
        .and_then(|value| value.strip_prefix("challenge:"))
        .unwrap_or("");
    match name {
        "totp" => MetaChallenge::Totp,
        "sms" => MetaChallenge::Sms,
        "whatsapp" => MetaChallenge::Whatsapp,
        "email" => MetaChallenge::Email,
        "approve" => MetaChallenge::Approve,
        "cookies" => MetaChallenge::Cookies,
        _ => MetaChallenge::Totp,
    }
}

fn meta_failure_signal(detail: Option<&str>) -> MetaLoginSignal {
    let name = detail.unwrap_or("");
    if name.starts_with("rate_limited") {
        MetaLoginSignal::Rate
    } else if name == "bad_credentials" || name == "wrong_password" {
        MetaLoginSignal::Bad
    } else if name == "network" {
        MetaLoginSignal::Offline
    } else if name == "timeout" {
        MetaLoginSignal::Timeout
    } else {
        // Captcha, passkey, unsupported checkpoint, or an unknown rejection:
        // the UI must offer the guided cookie fallback, never retry silently.
        MetaLoginSignal::Unsupported
    }
}

fn meta_login_signal(state: AuthState, detail: Option<&str>) -> Option<MetaLoginSignal> {
    match state {
        AuthState::WaitingForUsername => Some(MetaLoginSignal::Prompt),
        AuthState::Submitting => Some(MetaLoginSignal::Restart),
        AuthState::WaitingForPassword => Some(MetaLoginSignal::Challenge(MetaChallenge::Password)),
        AuthState::WaitingForCode => Some(MetaLoginSignal::Challenge(meta_challenge(detail))),
        AuthState::WaitingForCookies => Some(MetaLoginSignal::Challenge(MetaChallenge::Cookies)),
        AuthState::Connected => match detail {
            Some("password_login" | "cookie_login" | "restored_session") => {
                Some(MetaLoginSignal::Ok)
            }
            _ => None,
        },
        AuthState::Error => Some(meta_failure_signal(detail)),
        AuthState::Disconnected => Some(MetaLoginSignal::Offline),
        AuthState::WaitingForQr | AuthState::WaitingForPhone => None,
    }
}

/// Whether an incoming login event belongs to the current flow. A stale
/// SessionCookies/Connected from a superseded flow is dropped. Mirrors
/// `flow_event_allowed`.
///
/// LAW: flow_event_current_accepted
/// LAW: flow_event_stale_dropped
/// LAW: flow_event_unscoped_accepted
/// LAW: flow_event_no_current_drops
pub fn flow_event_allowed(current: Option<&str>, event: Option<&str>) -> bool {
    match (current, event) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(_), None) => true,
        (Some(current), Some(event)) => current == event,
    }
}

/// A new login_start is rejected while a login or challenge is in flight.
/// Mirrors `meta_start_allowed`.
///
/// LAW: meta_start_blocked_submitting
/// LAW: meta_start_blocked_challenge
/// LAW: meta_start_allowed_idle
pub fn meta_start_allowed(state: AuthState) -> bool {
    !matches!(
        state,
        AuthState::Submitting | AuthState::WaitingForPassword | AuthState::WaitingForCode
    )
}

/// Whether a rate-limited user may submit again. Mirrors `meta_retry_allowed`.
///
/// LAW: meta_retry_before_blocked
/// LAW: meta_retry_at_deadline_allowed
pub fn meta_retry_allowed(now_ms: i64, until_ms: i64) -> bool {
    now_ms >= until_ms
}

/// A run at least this long counts as healthy and resets the backoff.
pub const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// Mirrors `backoff_after_run` in `spec/LAWS.bend`.
///
/// LAW: healthy_run_resets_backoff
/// LAW: short_run_keeps_backoff
pub fn backoff_after_run(current: Backoff, healthy: bool) -> Backoff {
    if healthy { Backoff::initial() } else { current }
}

/// A history chunk at `last_chunk_ms` is complete once `quiet_ms` has passed
/// with no newer chunk. `last_chunk_ms == 0` means no chunk yet, so it never
/// completes. Mirrors `sync_quiet_completes` in `spec/LAWS.bend`.
///
/// LAW: sync_quiet_completes_after_threshold
/// LAW: sync_quiet_not_before_threshold
/// LAW: sync_quiet_needs_a_chunk
pub fn sync_quiet_completes(now_ms: i64, last_chunk_ms: i64, quiet_ms: i64) -> bool {
    last_chunk_ms > 0 && now_ms >= last_chunk_ms.saturating_add(quiet_ms)
}

/// A FRESH pairing that has not seen a single history chunk within `wait_ms`
/// is an error, not an endless "Syncing". A restored session never had new
/// history to receive, so it must never report this error. Mirrors
/// `sync_history_missing` in `spec/LAWS.bend`.
///
/// LAW: sync_history_missing_errors
/// LAW: sync_history_present_no_error
/// LAW: sync_history_not_connected_no_error
/// LAW: sync_history_missing_only_after_pairing
/// LAW: restored_session_no_history_error
pub fn sync_history_missing(
    now_ms: i64,
    connected_at_ms: i64,
    wait_ms: i64,
    saw_history: bool,
    fresh_pairing: bool,
) -> bool {
    fresh_pairing
        && !saw_history
        && connected_at_ms > 0
        && now_ms >= connected_at_ms.saturating_add(wait_ms)
}

/// Default quiet window before a non-100% history sync is treated as done.
pub const SYNC_QUIET_MS: i64 = 20_000;
/// Default wait for the first history chunk after a pairing/restore.
pub const SYNC_HISTORY_WAIT_MS: i64 = 45_000;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn env_millis(env: &[(OsString, OsString)], name: &str, default: i64) -> i64 {
    let configured = env
        .iter()
        .find(|(key, _)| key.to_str() == Some(name))
        .and_then(|(_, value)| value.to_str())
        .and_then(|value| value.parse::<u64>().ok());
    configured
        .or_else(|| std::env::var(name).ok().and_then(|value| value.parse::<u64>().ok()))
        .map(|millis| i64::try_from(millis).unwrap_or(i64::MAX))
        .unwrap_or(default)
}

/// Shared history-sync timing state for the watchdog thread. It lets the
/// supervisor turn a stalled `Syncing` into `UpToDate` (quiet completion) or
/// `Error` (no chunk after pairing) without changing the provider wire shape.
#[derive(Debug)]
pub struct SyncWatch {
    quiet_ms: i64,
    history_wait_ms: i64,
    connected_at: AtomicI64,
    fresh_pairing: AtomicBool,
    last_chunk: AtomicI64,
    done: AtomicI64,
    total: AtomicI64,
    finished: AtomicBool,
    stop: AtomicBool,
}

impl SyncWatch {
    pub fn from_env(env: &[(OsString, OsString)]) -> Self {
        Self {
            quiet_ms: env_millis(env, "CHATMUX_SYNC_QUIET_MS", SYNC_QUIET_MS),
            history_wait_ms: env_millis(
                env,
                "CHATMUX_SYNC_HISTORY_TIMEOUT_MS",
                SYNC_HISTORY_WAIT_MS,
            ),
            connected_at: AtomicI64::new(0),
            fresh_pairing: AtomicBool::new(false),
            last_chunk: AtomicI64::new(0),
            done: AtomicI64::new(0),
            total: AtomicI64::new(-1),
            finished: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        }
    }

    pub fn from_process_env() -> Self {
        Self::from_env(&[])
    }

    pub fn connected(&self, now: i64, fresh_pairing: bool) {
        // Only pair_success expects a new history sync.
        self.fresh_pairing
            .store(fresh_pairing, Ordering::Relaxed);
        self.connected_at
            .store(if fresh_pairing { now } else { 0 }, Ordering::Relaxed);
        self.last_chunk.store(0, Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
        self.total.store(-1, Ordering::Relaxed);
        self.finished.store(false, Ordering::Relaxed);
    }

    pub fn disconnected(&self) {
        self.connected_at.store(0, Ordering::Relaxed);
        self.fresh_pairing.store(false, Ordering::Relaxed);
        self.last_chunk.store(0, Ordering::Relaxed);
        // Mark the session finished so the watchdog cannot emit a stale
        // UpToDate/Error after the child is gone. The next Connected resets it.
        self.finished.store(true, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn observe(&self, phase: SyncPhase, done: u32, total: Option<u32>) {
        match phase {
            SyncPhase::Syncing => {
                // A new chunk starts (or resumes) a session's quiet window.
                self.finished.store(false, Ordering::Relaxed);
                self.last_chunk.store(now_ms(), Ordering::Relaxed);
                let done = i64::from(done);
                if done > self.done.load(Ordering::Relaxed) {
                    self.done.store(done, Ordering::Relaxed);
                }
                if let Some(total) = total {
                    self.total.store(i64::from(total), Ordering::Relaxed);
                }
            }
            SyncPhase::UpToDate | SyncPhase::Error => {
                self.finished.store(true, Ordering::Relaxed);
            }
            SyncPhase::Connecting => {}
        }
    }

    fn saw_history(&self) -> bool {
        self.last_chunk.load(Ordering::Relaxed) != 0
    }

    fn last_total(&self) -> Option<u32> {
        let total = self.total.load(Ordering::Relaxed);
        if total < 0 {
            Some(100)
        } else {
            Some(u32::try_from(total).unwrap_or(u32::MAX))
        }
    }

    fn last_done(&self) -> u32 {
        let done = self.done.load(Ordering::Relaxed).max(0);
        u32::try_from(done).unwrap_or(u32::MAX)
    }
}

/// Starts the WhatsApp history watchdog. It sends only `SyncProgress` events,
/// so it cannot alter auth or message state.
pub fn spawn_sync_watchdog(
    watch: Arc<SyncWatch>,
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name(String::from("wa-sync-watchdog"))
        .spawn(move || {
            while !watch.stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(100));
                if watch.finished.load(Ordering::Relaxed) {
                    continue;
                }
                let now = now_ms();
                if sync_quiet_completes(
                    now,
                    watch.last_chunk.load(Ordering::Relaxed),
                    watch.quiet_ms,
                ) {
                    let event = ProviderEvent::SyncProgress {
                        platform: Platform::WhatsApp,
                        phase: SyncPhase::UpToDate,
                        done: watch.last_done(),
                        total: watch.last_total(),
                    };
                    if events.try_send(event).is_ok() {
                        watch.finished.store(true, Ordering::Relaxed);
                        (wake)();
                    }
                    continue;
                }
                if sync_history_missing(
                    now,
                    watch.connected_at.load(Ordering::Relaxed),
                    watch.history_wait_ms,
                    watch.saw_history(),
                    watch.fresh_pairing.load(Ordering::Relaxed),
                ) {
                    eprintln!("provider-sidecar: WhatsApp history sync not received");
                    let event = ProviderEvent::SyncProgress {
                        platform: Platform::WhatsApp,
                        phase: SyncPhase::Error,
                        done: 0,
                        total: None,
                    };
                    if events.try_send(event).is_ok() {
                        watch.finished.store(true, Ordering::Relaxed);
                        (wake)();
                    }
                }
            }
        })
        .ok()
}

/// Restart delays, mirroring `Backoff` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backoff {
    B250,
    B500,
    B1000,
    B2000,
    B4000,
    B8000,
}

impl Backoff {
    /// LAW: backoff_starts_small
    pub fn initial() -> Self {
        Self::B250
    }

    /// LAW: backoff_250_grows
    /// LAW: backoff_500_grows
    /// LAW: backoff_1000_grows
    /// LAW: backoff_2000_grows
    /// LAW: backoff_4000_grows
    /// LAW: backoff_is_capped
    pub fn bump(self) -> Self {
        match self {
            Self::B250 => Self::B500,
            Self::B500 => Self::B1000,
            Self::B1000 => Self::B2000,
            Self::B2000 => Self::B4000,
            Self::B4000 | Self::B8000 => Self::B8000,
        }
    }

    pub fn duration(self) -> Duration {
        let millis = match self {
            Self::B250 => 250,
            Self::B500 => 500,
            Self::B1000 => 1_000,
            Self::B2000 => 2_000,
            Self::B4000 => 4_000,
            Self::B8000 => 8_000,
        };
        Duration::from_millis(millis)
    }
}

/// Failures at the sidecar boundary.
#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    #[error("wa-sidecar binary not found (set CHATMUX_SIDECAR or build sidecar-go)")]
    BinaryNotFound,
    #[error("wa-sidecar io: {0}")]
    Io(String),
    #[error("wa-sidecar command queue is full")]
    QueueFull,
    #[error("cookie store: {0}")]
    Cookie(String),
    #[error("sidecar state lock is poisoned")]
    Lock,
}

/// How to launch one sidecar.
#[derive(Clone)]
pub struct SidecarConfig {
    pub binary: PathBuf,
    pub data_dir: PathBuf,
    pub platform: Platform,
    /// Extra environment variables for the child. Used by the smoke test to
    /// exercise the bounded reader; normally empty.
    pub env: Vec<(OsString, OsString)>,
    /// Smoke-test hook: capture the child's stderr here so a test can prove a
    /// password never appears in the logs. Production routes it through the
    /// rotating field log (T-33).
    pub stderr_file: Option<PathBuf>,
    /// Production app log for provider/sync events (T-33). `None` in tests that
    /// do not inspect it.
    pub log_file: Option<PathBuf>,
    /// Embedded image (release builds); `None` for the debug override and the
    /// smoke tests, which pass an explicit binary.
    image: Option<&'static [u8]>,
}

impl std::fmt::Debug for SidecarConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidecarConfig")
            .field("binary", &self.binary)
            .field("data_dir", &self.data_dir)
            .field("platform", &self.platform)
            .field("env", &self.env)
            .field("stderr_file", &self.stderr_file)
            .field("log_file", &self.log_file)
            .field("image_bytes", &self.image.map(<[u8]>::len))
            .finish()
    }
}

impl SidecarConfig {
    pub fn new(binary: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            binary,
            data_dir,
            platform: Platform::WhatsApp,
            env: Vec::new(),
            stderr_file: None,
            log_file: None,
            image: None,
        }
    }

    /// Standard-location config: the embedded image is extracted under
    /// `<data_local_dir>/ChatMux/bin`. A debug build prefers a developer-built
    /// sidecar from [`find_binary`] (`CHATMUX_SIDECAR`, next to the exe, ...).
    /// Both logs live under `<data_local_dir>/ChatMux/logs` (T-33).
    pub fn resolve_embedded(image: &'static [u8]) -> Result<Self, SidecarError> {
        let data_dir = data_dir();
        let logs = data_dir.join("logs");
        let stderr_file = Some(logs.join("wa-sidecar.log"));
        let log_file = Some(logs.join("chatmux.log"));
        #[cfg(debug_assertions)]
        if let Some(binary) = find_binary() {
            let mut config = Self::new(binary, data_dir);
            config.stderr_file = stderr_file;
            config.log_file = log_file;
            return Ok(config);
        }
        let binary = data_dir.join("bin").join(binary_name());
        Ok(Self {
            binary,
            data_dir,
            platform: Platform::WhatsApp,
            env: Vec::new(),
            stderr_file,
            log_file,
            image: Some(image),
        })
    }

    /// Verifies the sha256 of the on-disk binary against the embedded image and
    /// re-extracts on a miss. Called before every spawn (law
    /// `sidecar_spawn_runs_only_matching`).
    pub fn ensure_ready(&self) -> Result<(), SidecarError> {
        binary::ensure_binary(&self.binary, self.image)
    }
}

fn data_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "ChatMux")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".chatmux"))
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "wa-sidecar.exe"
    } else {
        "wa-sidecar"
    }
}

/// Debug-only developer override: run a sidecar built by hand instead of the
/// embedded image. Release builds do not compile this, so a shipped app always
/// verifies the embedded binary.
#[cfg(debug_assertions)]
fn find_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CHATMUX_SIDECAR") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join(binary_name()));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("sidecar-go").join(binary_name()));
        candidates.push(cwd.join("target").join("debug").join(binary_name()));
    }
    candidates.into_iter().find(|path| path.is_file())
}

fn phase_to_u8(phase: SidecarPhase) -> u8 {
    match phase {
        SidecarPhase::Running => 0,
        SidecarPhase::Backoff => 1,
        SidecarPhase::Stopped => 2,
    }
}

fn phase_from_u8(value: u8) -> SidecarPhase {
    match value {
        1 => SidecarPhase::Backoff,
        2 => SidecarPhase::Stopped,
        _ => SidecarPhase::Running,
    }
}

/// UI-side handle. Cheap to clone; every call enqueues on a bounded channel.
/// One instance owns exactly one OS process, so an Instagram crash cannot touch
/// the WhatsApp supervisor (L5).
#[derive(Debug, Clone)]
pub struct SidecarProvider<M: PlatformMark> {
    commands: mpsc::Sender<SidecarCommand>,
    child: Arc<Mutex<Option<Child>>>,
    stopping: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    start: Arc<Mutex<Option<SidecarCommand>>>,
    phase: Arc<AtomicU8>,
    current_flow: Arc<Mutex<Option<String>>>,
    flow_active: Arc<AtomicBool>,
    data_dir: PathBuf,
    _mark: PhantomData<fn() -> M>,
}

/// WhatsApp's sidecar handle.
pub type WhatsAppProvider = SidecarProvider<WhatsAppMark>;
/// Instagram's sidecar handle.
pub type InstagramProvider = SidecarProvider<InstagramMark>;
/// Facebook Messenger's sidecar handle (a third isolated OS process).
pub type MessengerProvider = SidecarProvider<MessengerMark>;

impl<M: PlatformMark> SidecarProvider<M> {
    /// Sends an arbitrary protocol command (used by the smoke test).
    pub fn send(&self, command: SidecarCommand) -> Result<(), SidecarError> {
        self.commands
            .try_send(command)
            .map_err(|_| SidecarError::QueueFull)
    }

    /// Lazy activation: the caller invokes this only when the platform is
    /// selected. The command is remembered so a respawned child receives it.
    pub fn start(&self, data_dir: &Path) -> Result<(), SidecarError> {
        self.clear_login_flow();
        self.remember_start(data_dir, None, false)
    }

    /// T-33: start WhatsApp and let it seed the chat list from contacts when
    /// the local store has almost no rows.
    pub fn start_seeding_contacts(&self, data_dir: &Path) -> Result<(), SidecarError> {
        self.clear_login_flow();
        self.remember_start(data_dir, None, true)
    }

    /// Meta only: start with the pasted cookie string already in hand.
    pub fn start_with_cookies(&self, cookies: &str) -> Result<(), SidecarError> {
        self.clear_login_flow();
        self.remember_start(&self.data_dir, Some(CookieJar::new(cookies)), false)
    }

    /// Guided cookie import (Cookie header, cookies.txt, JSON, or cURL):
    /// normalize and validate, persist encrypted, then start the backend.
    /// The raw value never reaches a log: `CookieJar` has a redacted Debug.
    pub fn login_cookies(&self, raw: &str) -> Result<(), SidecarError> {
        let canonical = cookies::parse_cookie_input(M::PLATFORM, raw)
            .map_err(|error| SidecarError::Cookie(error.to_string()))?;
        cookies::save_cookies(&self.cookie_path(), M::PLATFORM, &canonical)
            .map_err(|error| SidecarError::Cookie(error.to_string()))?;
        self.start_with_cookies(&canonical)
    }

    /// Backwards-compatible T-14 name for `login_cookies`.
    pub fn login(&self, raw: &str) -> Result<(), SidecarError> {
        self.login_cookies(raw)
    }

    /// Start a native username/password login. The password is one-shot and
    /// zeroized in [`chat_core::Secret`]; it is never persisted. A second
    /// submit while a login/challenge is in flight is ignored.
    ///
    pub fn login_start(&self, username: &str, password: &str) -> Result<(), SidecarError> {
        if self.flow_active.load(Ordering::Relaxed) {
            return Ok(());
        }
        let flow_id = format!(
            "{}-{}",
            M::PLATFORM.as_str(),
            LOGIN_FLOW_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        if let Ok(mut guard) = self.current_flow.lock() {
            *guard = Some(flow_id.clone());
        }
        self.flow_active.store(true, Ordering::Relaxed);
        let result = self.send(SidecarCommand::LoginStart {
            platform: M::PLATFORM,
            flow_id,
            username: username.to_owned(),
            password: chat_core::Secret::new(password),
        });
        if result.is_err() {
            self.clear_login_flow();
        }
        result
    }

    /// Continue a 2FA challenge with a one-shot code.
    pub fn login_code(&self, code: &str) -> Result<(), SidecarError> {
        let flow_id = self
            .current_flow
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        let Some(flow_id) = flow_id else {
            return Ok(());
        };
        self.send(SidecarCommand::LoginCode {
            platform: M::PLATFORM,
            flow_id,
            code: chat_core::Secret::new(code),
        })
    }

    fn clear_login_flow(&self) {
        if let Ok(mut guard) = self.current_flow.lock() {
            *guard = None;
        }
        self.flow_active.store(false, Ordering::Relaxed);
    }

    /// Meta only: replay the encrypted cookie file if one exists, else start
    /// empty and let the sidecar ask for credentials.
    pub fn start_from_store(&self) -> Result<(), SidecarError> {
        self.clear_login_flow();
        let stored = cookies::load_cookies(&self.cookie_path(), M::PLATFORM)
            .map_err(|error| SidecarError::Cookie(error.to_string()))?;
        self.remember_start(&self.data_dir, stored.map(CookieJar::new), false)
    }

    fn cookie_path(&self) -> PathBuf {
        self.data_dir
            .join(format!("{}.cookies", M::PLATFORM.as_str()))
    }

    fn remember_start(
        &self,
        data_dir: &Path,
        cookies: Option<CookieJar>,
        seed_contacts: bool,
    ) -> Result<(), SidecarError> {
        let command = SidecarCommand::Start {
            platform: M::PLATFORM,
            data_dir: data_dir.to_string_lossy().into_owned(),
            cookies,
            seed_contacts,
        };
        if let Ok(mut guard) = self.start.lock() {
            *guard = Some(command.clone());
        }
        self.send(command)
    }

    pub fn mark_read(&self, room: RoomId, message_id: MessageId) -> Result<(), SidecarError> {
        self.send(SidecarCommand::MarkRead {
            room_id: room,
            message_id,
        })
    }

    pub fn fetch_history(
        &self,
        room: RoomId,
        before_id: Option<MessageId>,
        limit: u32,
    ) -> Result<(), SidecarError> {
        self.send(SidecarCommand::FetchHistory {
            req_id: format!("{}-history", M::PLATFORM.as_str()),
            room_id: room,
            before_id,
            limit,
        })
    }

    pub fn fetch_avatar(&self, owner: RoomId) -> Result<(), SidecarError> {
        self.send(SidecarCommand::FetchAvatar { owner })
    }

    /// Requests a clean stop. The supervisor still emits one Disconnected event
    /// when the process exits, then stops restarting.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = self.commands.try_send(SidecarCommand::Stop);
    }

    /// T-33: log the linked device out cleanly and clear the local session, so
    /// the supervisor's next run scans a fresh QR. The next auth state is
    /// modeled by `chat_core::relink_next_auth`.
    pub fn relink(&self) -> Result<(), SidecarError> {
        self.send(SidecarCommand::Relink)
    }

    /// Test/teardown hook: terminate the current child immediately.
    pub fn kill(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
    }

    /// Lines dropped by the bounded reader (oversized or unparseable).
    pub fn dropped_lines(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Current supervisor phase, used by `ensure_*` to decide whether a fresh
    /// supervisor is needed after Stop or a terminal failure.
    pub fn phase(&self) -> SidecarPhase {
        phase_from_u8(self.phase.load(Ordering::Relaxed))
    }

    /// Mirrors `should_attach`: only a stopped supervisor needs reattaching.
    pub fn should_reattach(&self) -> bool {
        should_attach(Some(self.phase()))
    }

    /// Media download adapter bound to this sidecar's command channel.
    pub fn fetcher(&self) -> media::SidecarFetcher {
        media::SidecarFetcher::new(self.commands.clone())
    }
}

static SEND_SEQ: AtomicU64 = AtomicU64::new(0);
static LOGIN_FLOW_SEQ: AtomicU64 = AtomicU64::new(1);

/// L4: sending is impossible without a `ConnectedToken` issued by chat-core.
impl<M: PlatformMark> ChatProvider for SidecarProvider<M> {
    type Platform = M;

    const SUPPORTS_FILES: bool = true;

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
        reply_to: Option<&MessageId>,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != M::PLATFORM {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = MessageId::new(format!(
            "{}-{}",
            M::PLATFORM.as_str(),
            SEND_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        self.commands
            .try_send(SidecarCommand::SendText {
                req_id: req_id.as_str().to_owned(),
                room_id: room.clone(),
                text: text.to_owned(),
                reply_to: reply_to.cloned(),
            })
            .map_err(|_| {
                CoreError::Provider(format!(
                    "{} sidecar command queue is full",
                    M::PLATFORM.as_str()
                ))
            })?;
        Ok(req_id)
    }

    fn send_file(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        path: &Path,
    ) -> Result<MessageId, CoreError> {
        if token.platform() != M::PLATFORM {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = MessageId::new(format!(
            "{}-{}",
            M::PLATFORM.as_str(),
            SEND_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        self.commands
            .try_send(SidecarCommand::SendFile {
                req_id: req_id.as_str().to_owned(),
                room_id: room.clone(),
                path: path.to_string_lossy().into_owned(),
            })
            .map_err(|_| {
                CoreError::Provider(format!(
                    "{} sidecar command queue is full",
                    M::PLATFORM.as_str()
                ))
            })?;
        Ok(req_id)
    }

    fn send_typing(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        typing: bool,
    ) -> Result<(), CoreError> {
        if token.platform() != M::PLATFORM {
            return Err(CoreError::NotConnected(token.platform()));
        }
        self.commands
            .try_send(SidecarCommand::Typing {
                room_id: room.clone(),
                typing,
            })
            .map_err(|_| {
                CoreError::Provider(format!(
                    "{} sidecar command queue is full",
                    M::PLATFORM.as_str()
                ))
            })
    }

    /// Item 9: the reaction capability is per platform (whatsmeow yes,
    /// messagix no), so the generic sidecar provider mirrors the mark's flag.
    const SUPPORTS_REACTIONS: bool = M::SUPPORTS_REACTIONS;

    fn set_reaction(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        message_id: &MessageId,
        sender: Option<&RoomId>,
        emoji: &str,
        present: bool,
    ) -> Result<(), CoreError> {
        if token.platform() != M::PLATFORM {
            return Err(CoreError::NotConnected(token.platform()));
        }
        self.commands
            .try_send(SidecarCommand::SetReaction {
                room_id: room.clone(),
                message_id: message_id.clone(),
                sender: sender.cloned(),
                emoji: emoji.to_owned(),
                present,
            })
            .map_err(|_| {
                CoreError::Provider(format!(
                    "{} sidecar command queue is full",
                    M::PLATFORM.as_str()
                ))
            })
    }
}

/// Starts the WhatsApp supervisor thread. Returns as soon as the thread owns
/// the process.
pub fn spawn(
    config: SidecarConfig,
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
) -> Result<WhatsAppProvider, SidecarError> {
    let mut config = config;
    config.platform = Platform::WhatsApp;
    spawn_for(config, events, wake)
}

/// Starts the Instagram supervisor thread. A separate process from WhatsApp, so
/// a crash on one platform never touches the other (L5).
pub fn spawn_instagram(
    config: SidecarConfig,
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
) -> Result<InstagramProvider, SidecarError> {
    let mut config = config;
    config.platform = Platform::Instagram;
    spawn_for(config, events, wake)
}

/// Starts the Messenger supervisor thread. One process per platform: a
/// Messenger crash never touches WhatsApp or Instagram (L5).
pub fn spawn_messenger(
    config: SidecarConfig,
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
) -> Result<MessengerProvider, SidecarError> {
    let mut config = config;
    config.platform = Platform::Messenger;
    spawn_for(config, events, wake)
}

/// Starts one supervisor thread for the platform selected by `M`.
pub fn spawn_for<M: PlatformMark>(
    config: SidecarConfig,
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
) -> Result<SidecarProvider<M>, SidecarError> {
    // Verify / extract now so the caller gets a clean error, and again before
    // every respawn inside the supervisor.
    config.ensure_ready()?;
    let data_dir = config.data_dir.clone();
    let (commands, command_rx) = mpsc::channel::<SidecarCommand>(CHANNEL_CAPACITY);
    let child = Arc::new(Mutex::new(None));
    let stopping = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicU64::new(0));
    let start = Arc::new(Mutex::new(None));
    let current_flow = Arc::new(Mutex::new(None));
    let flow_active = Arc::new(AtomicBool::new(false));
    // Backoff means "a supervisor exists and is starting"; it prevents a
    // duplicate attach before the first child is running.
    let phase = Arc::new(AtomicU8::new(phase_to_u8(SidecarPhase::Backoff)));

    let sync_watch = (config.platform == Platform::WhatsApp)
        .then(|| Arc::new(SyncWatch::from_env(&config.env)));
    let supervisor = Supervisor {
        config,
        events,
        wake,
        child: child.clone(),
        stopping: stopping.clone(),
        dropped: dropped.clone(),
        start: start.clone(),
        phase: phase.clone(),
        current_flow: current_flow.clone(),
        flow_active: flow_active.clone(),
        meta: MetaLoginState::Idle,
        sync_watch,
    };
    thread::Builder::new()
        .name(format!("{}-sidecar-supervisor", M::PLATFORM.as_str()))
        .spawn(move || supervisor.run(command_rx))
        .map_err(|error| SidecarError::Io(error.to_string()))?;

    Ok(SidecarProvider {
        commands,
        child,
        stopping,
        dropped,
        start,
        phase,
        current_flow,
        flow_active,
        data_dir,
        _mark: PhantomData,
    })
}

/// Holds the Job Object alive for exactly as long as the child runs. On other
/// OSes it is a zero-sized marker.
#[cfg(windows)]
struct LifecycleGuard {
    _job: win32_job::JobObject,
}

#[cfg(not(windows))]
struct LifecycleGuard;

struct Supervisor {
    config: SidecarConfig,
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
    child: Arc<Mutex<Option<Child>>>,
    stopping: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    start: Arc<Mutex<Option<SidecarCommand>>>,
    phase: Arc<AtomicU8>,
    current_flow: Arc<Mutex<Option<String>>>,
    flow_active: Arc<AtomicBool>,
    /// Provider-driven Meta login state (Instagram/Messenger). Mirrors
    /// `meta_login_transition` in spec/LAWS.bend.
    meta: MetaLoginState,
    /// WhatsApp history-sync watchdog state; `None` for the Meta supervisors.
    sync_watch: Option<Arc<SyncWatch>>,
}

impl Supervisor {
    fn run(mut self, mut commands: mpsc::Receiver<SidecarCommand>) {
        let mut backoff = Backoff::initial();
        let mut phase = SidecarPhase::Backoff;
        let mut auth = AuthState::Disconnected;

        let watchdog = self.sync_watch.clone().and_then(|watch| {
            spawn_sync_watchdog(watch, self.events.clone(), self.wake.clone())
        });

        loop {
            let (mut child, _guard) = match self.spawn_child() {
                Ok(spawned) => spawned,
                Err(error) => {
                    eprintln!("provider-sidecar: spawn failed: {error}");
                    phase = phase_transition(phase, SidecarSignal::Crash);
                    self.set_phase(phase);
                    self.emit_crash(&mut auth);
                    if !self.should_continue(phase) {
                        break;
                    }
                    thread::sleep(backoff.duration());
                    backoff = backoff.bump();
                    phase = phase_transition(phase, SidecarSignal::Restart);
                    self.set_phase(phase);
                    continue;
                }
            };

            phase = phase_transition(phase, SidecarSignal::Restart);
            self.set_phase(phase);
            let started_at = Instant::now();

            let mut stdin = child.stdin.take();
            let stdout = child.stdout.take();
            if stdin.is_none() || stdout.is_none() {
                eprintln!("provider-sidecar: child pipes unavailable");
                let _ = child.kill();
                let _ = child.wait();
                phase = phase_transition(phase, SidecarSignal::Crash);
                self.set_phase(phase);
                self.emit_crash(&mut auth);
                if !self.should_continue(phase) {
                    break;
                }
                thread::sleep(backoff.duration());
                backoff = backoff.bump();
                phase = phase_transition(phase, SidecarSignal::Restart);
                self.set_phase(phase);
                continue;
            }

            // Replay the remembered Start before the writer takes stdin: a
            // respawned child otherwise sits idle forever.
            if let Some(start) = self.start_command()
                && let Some(writer) = stdin.as_mut()
                && ipc::write_command(writer, &start).is_err()
            {
                eprintln!("provider-sidecar: failed to replay Start");
            }

            if let Ok(mut guard) = self.child.lock() {
                *guard = Some(child);
            }

            // The replayed Start makes the Go sidecar emit WaitingForQr (fresh
            // session) or Connected + restored_session (stored session); `send`
            // routes both through `whatsapp_auth_transition`.

            let alive = Arc::new(AtomicBool::new(true));
            let writer_alive = alive.clone();
            let writer_stopping = self.stopping.clone();
            let writer = thread::Builder::new()
                .name(String::from("wa-sidecar-writer"))
                .spawn(move || writer_loop(stdin, commands, writer_stopping, writer_alive));

            let writer = match writer {
                Ok(handle) => handle,
                Err(error) => {
                    eprintln!("provider-sidecar: writer thread failed: {error}");
                    alive.store(false, Ordering::Relaxed);
                    self.kill_child();
                    phase = phase_transition(phase, SidecarSignal::Crash);
                    self.set_phase(phase);
                    self.emit_crash(&mut auth);
                    break;
                }
            };

            if let Some(stdout) = stdout {
                let mut reader = IpcReader::new(BufReader::new(stdout));
                loop {
                    match reader.next_event() {
                        Ok(Some(event)) => {
                            if !self.send(&mut auth, event) {
                                self.stopping.store(true, Ordering::Relaxed);
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            eprintln!("provider-sidecar: read failed: {error}");
                            break;
                        }
                    }
                }
                self.dropped
                    .fetch_add(reader.dropped_lines(), Ordering::Relaxed);
            }

            alive.store(false, Ordering::Relaxed);
            match writer.join() {
                Ok(receiver) => commands = receiver,
                Err(_) => {
                    eprintln!("provider-sidecar: writer thread panicked");
                    self.kill_child();
                    phase = phase_transition(phase, SidecarSignal::Crash);
                    self.set_phase(phase);
                    self.emit_crash(&mut auth);
                    break;
                }
            }

            if let Ok(mut guard) = self.child.lock()
                && let Some(mut child) = guard.take()
            {
                let _ = child.wait();
            }

            let healthy = started_at.elapsed() >= HEALTHY_RUN;
            let stopped = self.stopping.load(Ordering::Relaxed);
            phase = if stopped {
                phase_transition(phase, SidecarSignal::Stop)
            } else {
                phase_transition(phase, SidecarSignal::Crash)
            };
            self.set_phase(phase);
            // L5: the crash event is scoped to this platform only; the core
            // reducer decides the auth slot.
            self.emit_crash(&mut auth);
            if !self.should_continue(phase) {
                break;
            }
            backoff = backoff_after_run(backoff, healthy);
            thread::sleep(backoff.duration());
            backoff = backoff.bump();
            phase = phase_transition(phase, SidecarSignal::Restart);
            self.set_phase(phase);
        }

        if let Some(watch) = self.sync_watch.as_ref() {
            watch.stop.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = watchdog {
            let _ = handle.join();
        }
    }

    fn should_continue(&self, phase: SidecarPhase) -> bool {
        phase_allows_spawn(phase) && !self.stopping.load(Ordering::Relaxed)
    }

    fn set_phase(&self, phase: SidecarPhase) {
        self.phase.store(phase_to_u8(phase), Ordering::Relaxed);
    }

    fn start_command(&self) -> Option<SidecarCommand> {
        self.start.lock().ok().and_then(|guard| guard.clone())
    }

    fn kill_child(&self) {
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn spawn_child(&self) -> Result<(Child, LifecycleGuard), SidecarError> {
        // LAW: sidecar_spawn_runs_only_matching — verify before every spawn.
        self.config.ensure_ready()?;
        let mut command = Command::new(&self.config.binary);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        match self.config.stderr_file.as_ref() {
            // Piped, not a raw file: the reader thread redacts every line and
            // enforces rotation while the sidecar runs (T-33).
            Some(_) => {
                command.stderr(Stdio::piped());
            }
            None => {
                command.stderr(Stdio::inherit());
            }
        }
        for (key, value) in &self.config.env {
            command.env(key, value);
        }
        #[cfg(target_os = "linux")]
        {
            linux_job::configure(&mut command);
            linux_job::install_pdeathsig(&mut command);
        }

        #[cfg(windows)]
        {
            // CREATE_SUSPENDED: spawn running would let the child race ahead
            // before the Job Object owns it.
            let suspended = win32_job::spawn_suspended(&mut command)
                .map_err(|error| SidecarError::Io(error.to_string()))?;
            let job = match win32_job::JobObject::new() {
                Ok(job) => job,
                // Dropping `suspended` kills and waits, so no orphan escapes.
                Err(error) => return Err(SidecarError::Io(error.to_string())),
            };
            if let Err(error) = suspended.assign(&job) {
                return Err(SidecarError::Io(error.to_string()));
            }
            let mut child = suspended
                .resume()
                .map_err(|error| SidecarError::Io(error.to_string()))?;
            self.attach_stderr(&mut child);
            Ok((child, LifecycleGuard { _job: job }))
        }

        #[cfg(not(windows))]
        {
            let mut child = command
                .spawn()
                .map_err(|error| SidecarError::Io(error.to_string()))?;
            self.attach_stderr(&mut child);
            Ok((child, LifecycleGuard))
        }
    }

    /// T-33: redact the child's stderr into the rotating field log.
    fn attach_stderr(&self, child: &mut Child) {
        let Some(path) = self.config.stderr_file.clone() else {
            return;
        };
        if let Some(stderr) = child.stderr.take() {
            logs::spawn_redacting_stderr(stderr, path);
        }
    }

    fn send(&mut self, auth: &mut AuthState, event: ProviderEvent) -> bool {
        // L5: drop any event the sidecar tagged with another platform before it
        // can reach this platform's auth transition or the core reducer.
        let source = event.platform();
        if !event_platform_allowed(self.config.platform, source) {
            eprintln!(
                "provider-sidecar: dropped {} event from the {} supervisor",
                source.as_str(),
                self.config.platform.as_str()
            );
            return true;
        }
        // A superseded login flow must never persist cookies or connect.
        let current = self
            .current_flow
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        let event_flow = match &event {
            ProviderEvent::AuthChanged { flow_id, .. }
            | ProviderEvent::SessionCookies { flow_id, .. } => flow_id.clone(),
            _ => None,
        };
        let scoped = matches!(
            event,
            ProviderEvent::AuthChanged { .. } | ProviderEvent::SessionCookies { .. }
        );
        if scoped && !flow_event_allowed(current.as_deref(), event_flow.as_deref()) {
            eprintln!(
                "provider-sidecar: dropped stale {} login event from the {} supervisor",
                source.as_str(),
                self.config.platform.as_str()
            );
            return true;
        }
        if let Some(path) = self.config.log_file.as_ref() {
            logs::log_event(path, &event);
        }
        let event = match event {
            ProviderEvent::AuthChanged {
                platform,
                state,
                detail,
                flow_id,
            } => match self.next_auth(state, detail.as_deref()) {
                Some(next) => {
                    *auth = next;
                    if matches!(platform, Platform::Instagram | Platform::Messenger)
                        && matches!(
                            next,
                            AuthState::Connected | AuthState::Error | AuthState::Disconnected
                        )
                    {
                        self.clear_login_flow();
                    }
                    ProviderEvent::AuthChanged {
                        platform,
                        state: *auth,
                        detail,
                        flow_id,
                    }
                }
                None => {
                    // L4: a bare Connected without a sidecar signal is not
                    // allowed to issue a ConnectedToken.
                    eprintln!(
                        "provider-sidecar: dropped {} Connected without its signal",
                        platform.as_str()
                    );
                    return true;
                }
            },
            // Only the supervisor persists cookies; the UI never sees them.
            ProviderEvent::SessionCookies {
                platform,
                cookies,
                flow_id,
            } => {
                let _ = flow_id;
                if matches!(platform, Platform::Instagram | Platform::Messenger)
                    && let Err(error) =
                        cookies::save_cookies(&self.cookie_path(), platform, cookies.as_str())
                {
                    eprintln!(
                        "provider-sidecar: failed to persist {} cookies: {error}",
                        platform.as_str()
                    );
                }
                return true;
            }
            other => other,
        };
        self.observe_sync(&event);
        if self.events.blocking_send(event).is_err() {
            return false;
        }
        (self.wake)();
        true
    }

    /// Feed the watchdog only events that are actually forwarded. Auth changes
    /// bound a session; progress chunks start/reset the quiet window.
    fn observe_sync(&self, event: &ProviderEvent) {
        let Some(watch) = self.sync_watch.as_ref() else {
            return;
        };
        match event {
            ProviderEvent::AuthChanged {
                platform: Platform::WhatsApp,
                state,
                detail,
                ..
            } => match state {
                AuthState::Connected => {
                    let fresh_pairing = detail.as_deref() == Some("pair_success");
                    watch.connected(now_ms(), fresh_pairing);
                }
                AuthState::WaitingForQr
                | AuthState::Disconnected
                | AuthState::Error => watch.disconnected(),
                _ => {}
            },
            ProviderEvent::SyncProgress {
                platform: Platform::WhatsApp,
                phase,
                done,
                total,
            } => watch.observe(*phase, *done, *total),
            _ => {}
        }
    }

    fn clear_login_flow(&self) {
        if let Ok(mut guard) = self.current_flow.lock() {
            *guard = None;
        }
        self.flow_active.store(false, Ordering::Relaxed);
    }

    fn cookie_path(&self) -> PathBuf {
        self.config
            .data_dir
            .join(format!("{}.cookies", self.config.platform.as_str()))
    }

    /// Map one sidecar AuthChanged onto the platform's pure transition. Only
    /// signals the Go sidecar actually emits are accepted.
    fn next_auth(&mut self, state: AuthState, detail: Option<&str>) -> Option<AuthState> {
        match self.config.platform {
            Platform::WhatsApp => {
                let signal = match state {
                    AuthState::WaitingForQr => Some(WhatsAppAuthSignal::QrWait),
                    AuthState::Connected => match detail {
                        Some("pair_success") => Some(WhatsAppAuthSignal::PairOk),
                        Some("restored_session") => Some(WhatsAppAuthSignal::RestoredOk),
                        _ => None,
                    },
                    AuthState::Error => Some(WhatsAppAuthSignal::WaError),
                    AuthState::Disconnected => Some(WhatsAppAuthSignal::WaOffline),
                    _ => None,
                };
                signal.map(|signal| whatsapp_auth_transition(state, signal))
            }
            Platform::Instagram | Platform::Messenger => {
                let signal = meta_login_signal(state, detail)?;
                let next = meta_login_transition(self.meta, signal);
                self.meta = next;
                Some(meta_ui_state(next))
            }
            _ => None,
        }
    }

    fn emit_crash(&mut self, auth: &mut AuthState) {
        // Stop the history watchdog before the crash event: a stale timer must
        // never mark this dead session UpToDate or Error. Every spawn/pipe/
        // process-failure path funnels through here.
        if let Some(watch) = self.sync_watch.as_ref() {
            watch.disconnected();
        }
        // The auth transition mirrors `wa_crash_disconnects` /
        // `ig_crash_disconnects`; SidecarCrashed is the L5 fault signal the core
        // reducer handles.
        self.clear_login_flow();
        *auth = match self.config.platform {
            Platform::WhatsApp => whatsapp_auth_transition(*auth, WhatsAppAuthSignal::WaOffline),
            Platform::Instagram => {
                self.meta = MetaLoginState::Idle;
                instagram_auth_transition(*auth, InstagramAuthSignal::Offline)
            }
            Platform::Messenger => {
                self.meta = MetaLoginState::Idle;
                meta_offline_state()
            }
            _ => AuthState::Disconnected,
        };
        let _ = self.events.blocking_send(ProviderEvent::AuthChanged {
            platform: self.config.platform,
            state: *auth,
            detail: None,
            flow_id: None,
        });
        let _ = self.events.blocking_send(ProviderEvent::SidecarCrashed {
            platform: self.config.platform,
        });
        (self.wake)();
    }
}

fn writer_loop(
    mut stdin: Option<std::process::ChildStdin>,
    mut commands: mpsc::Receiver<SidecarCommand>,
    stopping: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
) -> mpsc::Receiver<SidecarCommand> {
    loop {
        if !alive.load(Ordering::Relaxed) {
            return commands;
        }
        match commands.try_recv() {
            Ok(command) => {
                let is_stop = matches!(command, SidecarCommand::Stop);
                if is_stop {
                    stopping.store(true, Ordering::Relaxed);
                }
                let wrote = match stdin.as_mut() {
                    Some(writer) => ipc::write_command(writer, &command).is_ok(),
                    None => false,
                };
                if !wrote || is_stop {
                    alive.store(false, Ordering::Relaxed);
                    return commands;
                }
            }
            Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => {
                alive.store(false, Ordering::Relaxed);
                return commands;
            }
        }
    }
}
