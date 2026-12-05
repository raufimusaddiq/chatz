#![deny(unsafe_code)]

//! ChatProvider implementation on top of the `wa-sidecar` Go process.
//!
//! BLUEPRINT 8C. The sidecar is spawned lazily (the caller only calls [spawn]
//! when the WhatsApp platform is activated), with `CREATE_NO_WINDOW` on Windows,
//! a Job Object with `KILL_ON_JOB_CLOSE`, `PR_SET_PDEATHSIG` + its own process
//! group on Linux, and the Go stdin-EOF watchdog on every OS.
//!
//! If the process exits, the supervisor emits
//! `ProviderEvent::SidecarCrashed { platform }` and restarts it with a capped
//! exponential backoff. chat-core's L5 reducer then moves only the WhatsApp auth
//! slot to `Disconnected`; Telegram and the UI are untouched.
//!
//! Distribution: the Go binary is **not** embedded with `include_bytes!`. It is
//! looked up in this order: `CHATMUX_SIDECAR`, next to the running executable,
//! `sidecar-go/wa-sidecar(.exe)` in the working directory, then
//! `target/debug/wa-sidecar(.exe)`. The data directory comes from the
//! `directories` crate (`data_local_dir()/ChatMux`), never a hard-coded path.

pub mod ipc;

#[cfg(target_os = "linux")]
mod linux_job;
#[cfg(windows)]
mod win32_job;

use std::ffi::OsString;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chat_core::{
    AuthState, ChatProvider, ConnectedToken, CoreError, MessageId, Platform, ProviderEvent, RoomId,
    SidecarCommand,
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
    #[error("sidecar state lock is poisoned")]
    Lock,
}

/// How to launch one sidecar.
#[derive(Debug, Clone)]
pub struct SidecarConfig {
    pub binary: PathBuf,
    pub data_dir: PathBuf,
    pub platform: Platform,
    /// Extra environment variables for the child. Used by the smoke test to
    /// exercise the bounded reader; normally empty.
    pub env: Vec<(OsString, OsString)>,
}

impl SidecarConfig {
    pub fn new(binary: PathBuf, data_dir: PathBuf) -> Self {
        Self {
            binary,
            data_dir,
            platform: Platform::WhatsApp,
            env: Vec::new(),
        }
    }

    /// Standard-location config: `CHATMUX_SIDECAR` or a known binary location,
    /// and `directories::ProjectDirs` for the session data directory.
    pub fn resolve() -> Result<Self, SidecarError> {
        let data_dir = directories::ProjectDirs::from("", "", "ChatMux")
            .map(|dirs| dirs.data_local_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".chatmux"));
        let binary = find_binary().ok_or(SidecarError::BinaryNotFound)?;
        Ok(Self::new(binary, data_dir))
    }
}

fn binary_name() -> &'static str {
    if cfg!(windows) {
        "wa-sidecar.exe"
    } else {
        "wa-sidecar"
    }
}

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
#[derive(Debug, Clone)]
pub struct WhatsAppProvider {
    commands: mpsc::Sender<SidecarCommand>,
    child: Arc<Mutex<Option<Child>>>,
    stopping: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    start: Arc<Mutex<Option<SidecarCommand>>>,
    phase: Arc<AtomicU8>,
}

impl WhatsAppProvider {
    /// Sends an arbitrary protocol command (used by the smoke test).
    pub fn send(&self, command: SidecarCommand) -> Result<(), SidecarError> {
        self.commands
            .try_send(command)
            .map_err(|_| SidecarError::QueueFull)
    }

    /// Lazy activation: the caller invokes this only when WhatsApp is selected.
    /// The command is remembered so a respawned child receives it again.
    pub fn start(&self, data_dir: &Path) -> Result<(), SidecarError> {
        let command = SidecarCommand::Start {
            platform: Platform::WhatsApp,
            data_dir: data_dir.to_string_lossy().into_owned(),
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
            req_id: String::from("wa-history"),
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

    /// Current supervisor phase, used by `ensure_whatsapp` to decide whether a
    /// fresh supervisor is needed after Stop or a terminal failure.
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
impl ChatProvider for WhatsAppProvider {
    type Platform = WhatsAppMark;

    fn send_text(
        &self,
        token: &ConnectedToken<'_, Self::Platform>,
        room: &RoomId,
        text: &str,
    ) -> Result<(), CoreError> {
        if token.platform() != Platform::WhatsApp {
            return Err(CoreError::NotConnected(token.platform()));
        }
        let req_id = format!("wa-{}", SEND_SEQ.fetch_add(1, Ordering::Relaxed));
        self.commands
            .try_send(SidecarCommand::SendText {
                req_id,
                room_id: room.clone(),
                text: text.to_owned(),
                reply_to: None,
            })
            .map_err(|_| CoreError::Provider(String::from("wa-sidecar command queue is full")))
    }
}

/// Starts the supervisor thread. Returns as soon as the thread owns the process.
pub fn spawn(
    config: SidecarConfig,
    events: mpsc::Sender<ProviderEvent>,
    wake: Wake,
) -> Result<WhatsAppProvider, SidecarError> {
    if !config.binary.is_file() {
        return Err(SidecarError::BinaryNotFound);
    }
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
        .name(String::from("wa-sidecar-supervisor"))
        .spawn(move || supervisor.run(command_rx))
        .map_err(|error| SidecarError::Io(error.to_string()))?;

    Ok(WhatsAppProvider {
        commands,
        child,
        stopping,
        dropped,
        start,
        phase,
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
        let event = match event {
            ProviderEvent::AuthChanged {
                platform: Platform::WhatsApp,
                state,
                detail,
            } => {
                let signal = match state {
                    AuthState::WaitingForQr => Some(WhatsAppAuthSignal::QrWait),
                    AuthState::Connected => match detail.as_deref() {
                        Some("pair_success") => Some(WhatsAppAuthSignal::PairOk),
                        Some("restored_session") => Some(WhatsAppAuthSignal::RestoredOk),
                        // A bare Connected without a sidecar signal is not
                        // allowed to issue a ConnectedToken (L4).
                        _ => None,
                    },
                    AuthState::Error => Some(WhatsAppAuthSignal::WaError),
                    AuthState::Disconnected => Some(WhatsAppAuthSignal::WaOffline),
                    _ => None,
                };
                match signal {
                    Some(signal) => {
                        *auth = whatsapp_auth_transition(*auth, signal);
                        ProviderEvent::AuthChanged {
                            platform: Platform::WhatsApp,
                            state: *auth,
                            detail,
                        }
                    }
                    None => {
                        eprintln!(
                            "provider-sidecar: dropped WhatsApp Connected without pair/restored signal"
                        );
                        return true;
                    }
                }
            }
            other => other,
        };
        if self.events.blocking_send(event).is_err() {
            return false;
        }
        (self.wake)();
        true
    }

    fn emit_auth_signal(
        &mut self,
        auth: &mut AuthState,
        signal: WhatsAppAuthSignal,
        detail: Option<String>,
    ) {
        *auth = whatsapp_auth_transition(*auth, signal);
        let _ = self.events.blocking_send(ProviderEvent::AuthChanged {
            platform: self.config.platform,
            state: *auth,
            detail,
        });
        (self.wake)();
    }

    fn emit_crash(&mut self, auth: &mut AuthState) {
        // The auth transition mirrors `wa_crash_disconnects`; SidecarCrashed is
        // the L5 fault signal the core reducer handles.
        self.emit_auth_signal(auth, WhatsAppAuthSignal::WaOffline, None);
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
