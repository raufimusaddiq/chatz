#![deny(unsafe_code)]

//! ChatProvider implementations on top of the `wa-sidecar` Go process, which
//! serves both WhatsApp and Instagram (BLUEPRINT 8C). The binary name predates
//! the second platform; keeping it avoids churning the distribution paths.
//!
//! Each platform gets its own supervisor thread and OS process ([spawn] for
//! WhatsApp, [spawn_instagram] for Instagram), so a crash of one never touches
//! the other (L5). The sidecar is spawned lazily (the caller only calls
//! `spawn*` when the platform is activated), with `CREATE_NO_WINDOW` on Windows,
//! a Job Object with `KILL_ON_JOB_CLOSE`, `PR_SET_PDEATHSIG` + its own process
//! group on Linux, and the Go stdin-EOF watchdog on every OS.
//!
//! If the process exits, the supervisor emits
//! `ProviderEvent::SidecarCrashed { platform }` and restarts it with a capped
//! exponential backoff. chat-core's L5 reducer then moves only that platform's
//! auth slot to `Disconnected`; the other providers and the UI are untouched.
//!
//! Instagram logs in with pasted session cookies (no QR). They are persisted by
//! [`cookies`] with the shared `session-crypto` at-rest scheme before `Start`.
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
pub mod ipc;

#[cfg(target_os = "linux")]
mod linux_job;
#[cfg(windows)]
mod win32_job;

use std::ffi::OsString;
use std::io::BufReader;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chat_core::{
    AuthState, ChatProvider, ConnectedToken, CookieJar, CoreError, MessageId, Platform,
    ProviderEvent, RoomId, SidecarCommand,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;

use ipc::IpcReader;

mod cookies;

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

/// One supervised OS process per platform (L5). The mark picks the
/// `ConnectedToken` capability and the wire platform name.
pub trait PlatformMark: 'static + Clone + std::fmt::Debug {
    const PLATFORM: Platform;
}

impl PlatformMark for WhatsAppMark {
    const PLATFORM: Platform = Platform::WhatsApp;
}

impl PlatformMark for InstagramMark {
    const PLATFORM: Platform = Platform::Instagram;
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

/// A run at least this long counts as healthy and resets the backoff.
pub const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// Mirrors `backoff_after_run` in `spec/LAWS.bend`.
///
/// LAW: healthy_run_resets_backoff
/// LAW: short_run_keeps_backoff
pub fn backoff_after_run(current: Backoff, healthy: bool) -> Backoff {
    if healthy { Backoff::initial() } else { current }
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
            image: None,
        }
    }

    /// Standard-location config: the embedded image is extracted under
    /// `<data_local_dir>/ChatMux/bin`. A debug build prefers a developer-built
    /// sidecar from [`find_binary`] (`CHATMUX_SIDECAR`, next to the exe, ...).
    pub fn resolve_embedded(image: &'static [u8]) -> Result<Self, SidecarError> {
        let data_dir = data_dir();
        #[cfg(debug_assertions)]
        if let Some(binary) = find_binary() {
            return Ok(Self::new(binary, data_dir));
        }
        let binary = data_dir.join("bin").join(binary_name());
        Ok(Self {
            binary,
            data_dir,
            platform: Platform::WhatsApp,
            env: Vec::new(),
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
    data_dir: PathBuf,
    _mark: PhantomData<fn() -> M>,
}

/// WhatsApp's sidecar handle.
pub type WhatsAppProvider = SidecarProvider<WhatsAppMark>;
/// Instagram's sidecar handle.
pub type InstagramProvider = SidecarProvider<InstagramMark>;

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
        self.remember_start(data_dir, None)
    }

    /// Instagram only: start with the pasted cookie string already in hand.
    pub fn start_with_cookies(&self, cookies: &str) -> Result<(), SidecarError> {
        self.remember_start(&self.data_dir, Some(CookieJar::new(cookies)))
    }

    /// Instagram only: persist the cookies encrypted, then start the backend.
    /// The plaintext never reaches a log: `CookieJar` has a redacted Debug.
    pub fn login(&self, cookies: &str) -> Result<(), SidecarError> {
        cookies::save_cookies(&self.cookie_path(), cookies)
            .map_err(|error| SidecarError::Cookie(error.to_string()))?;
        self.start_with_cookies(cookies)
    }

    /// Instagram only: replay the encrypted cookie file if one exists, else
    /// start empty and let the sidecar ask the user for cookies.
    pub fn start_from_store(&self) -> Result<(), SidecarError> {
        let stored = cookies::load_cookies(&self.cookie_path())
            .map_err(|error| SidecarError::Cookie(error.to_string()))?;
        self.remember_start(&self.data_dir, stored.map(CookieJar::new))
    }

    fn cookie_path(&self) -> PathBuf {
        self.data_dir.join("instagram.cookies")
    }

    fn remember_start(
        &self,
        data_dir: &Path,
        cookies: Option<CookieJar>,
    ) -> Result<(), SidecarError> {
        let command = SidecarCommand::Start {
            platform: M::PLATFORM,
            data_dir: data_dir.to_string_lossy().into_owned(),
            cookies,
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

    /// Requests a clean stop. The supervisor still emits one Disconnected event
    /// when the process exits, then stops restarting.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Relaxed);
        let _ = self.commands.try_send(SidecarCommand::Stop);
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
}

static SEND_SEQ: AtomicU64 = AtomicU64::new(0);

/// L4: sending is impossible without a `ConnectedToken` issued by chat-core.
impl<M: PlatformMark> ChatProvider for SidecarProvider<M> {
    type Platform = M;

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
    ) -> Result<(), CoreError> {
        if token.platform() != M::PLATFORM {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = format!(
            "{}-{}",
            M::PLATFORM.as_str(),
            SEND_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        self.commands
            .try_send(SidecarCommand::SendText {
                req_id,
                room_id: room.clone(),
                text: text.to_owned(),
                reply_to: None,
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
    // Backoff means "a supervisor exists and is starting"; it prevents a
    // duplicate attach before the first child is running.
    let phase = Arc::new(AtomicU8::new(phase_to_u8(SidecarPhase::Backoff)));

    let supervisor = Supervisor {
        config,
        events,
        wake,
        child: child.clone(),
        stopping: stopping.clone(),
        dropped: dropped.clone(),
        start: start.clone(),
        phase: phase.clone(),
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
}

impl Supervisor {
    fn run(mut self, mut commands: mpsc::Receiver<SidecarCommand>) {
        let mut backoff = Backoff::initial();
        let mut phase = SidecarPhase::Backoff;
        let mut auth = AuthState::Disconnected;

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
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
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
            let child = suspended
                .resume()
                .map_err(|error| SidecarError::Io(error.to_string()))?;
            Ok((child, LifecycleGuard { _job: job }))
        }

        #[cfg(not(windows))]
        {
            let child = command
                .spawn()
                .map_err(|error| SidecarError::Io(error.to_string()))?;
            Ok((child, LifecycleGuard))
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
        let event = match event {
            ProviderEvent::AuthChanged {
                platform,
                state,
                detail,
            } => match self.next_auth(*auth, state, detail.as_deref()) {
                Some(next) => {
                    *auth = next;
                    ProviderEvent::AuthChanged {
                        platform,
                        state: *auth,
                        detail,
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
            other => other,
        };
        if self.events.blocking_send(event).is_err() {
            return false;
        }
        (self.wake)();
        true
    }

    /// Map one sidecar AuthChanged onto the platform's pure transition. Only
    /// signals the Go sidecar actually emits are accepted.
    fn next_auth(
        &self,
        prev: AuthState,
        state: AuthState,
        detail: Option<&str>,
    ) -> Option<AuthState> {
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
                signal.map(|signal| whatsapp_auth_transition(prev, signal))
            }
            Platform::Instagram => {
                let signal = match state {
                    AuthState::WaitingForCookies => Some(InstagramAuthSignal::NoCookies),
                    AuthState::Connected => match detail {
                        Some("cookie_login") => Some(InstagramAuthSignal::CookiesOk),
                        _ => None,
                    },
                    AuthState::Error => Some(InstagramAuthSignal::Rejected),
                    AuthState::Disconnected => Some(InstagramAuthSignal::Offline),
                    _ => None,
                };
                signal.map(|signal| instagram_auth_transition(prev, signal))
            }
            _ => None,
        }
    }

    fn emit_crash(&mut self, auth: &mut AuthState) {
        // The auth transition mirrors `wa_crash_disconnects` /
        // `ig_crash_disconnects`; SidecarCrashed is the L5 fault signal the core
        // reducer handles.
        *auth = match self.config.platform {
            Platform::WhatsApp => whatsapp_auth_transition(*auth, WhatsAppAuthSignal::WaOffline),
            Platform::Instagram => instagram_auth_transition(*auth, InstagramAuthSignal::Offline),
            _ => AuthState::Disconnected,
        };
        let _ = self.events.blocking_send(ProviderEvent::AuthChanged {
            platform: self.config.platform,
            state: *auth,
            detail: None,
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
