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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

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

/// Mirrors `wa_start` in `spec/LAWS.bend`: a fresh WhatsApp sidecar starts on
/// the QR step, never Connected.
pub fn whatsapp_auth_on_start() -> AuthState {
    AuthState::WaitingForQr
}

/// Mirrors `wa_pair_success` in `spec/LAWS.bend`: only the provider's pairing
/// success event may move the slot to Connected.
pub fn whatsapp_auth_on_pair_success() -> AuthState {
    AuthState::Connected
}

/// Mirrors `wa_sidecar_crash` in `spec/LAWS.bend`: a crash only disconnects
/// this platform; the caller scopes it to WhatsApp.
pub fn whatsapp_auth_on_crash() -> AuthState {
    AuthState::Disconnected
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
    pub fn initial() -> Self {
        Self::B250
    }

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

/// UI-side handle. Cheap to clone; every call enqueues on a bounded channel.
#[derive(Debug, Clone)]
pub struct WhatsAppProvider {
    commands: mpsc::Sender<SidecarCommand>,
    child: Arc<Mutex<Option<Child>>>,
    stopping: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

impl WhatsAppProvider {
    /// Sends an arbitrary protocol command (used by the smoke test).
    pub fn send(&self, command: SidecarCommand) -> Result<(), SidecarError> {
        self.commands
            .try_send(command)
            .map_err(|_| SidecarError::QueueFull)
    }

    /// Lazy activation: the caller invokes this only when WhatsApp is selected.
    pub fn start(&self, data_dir: &Path) -> Result<(), SidecarError> {
        self.send(SidecarCommand::Start {
            platform: Platform::WhatsApp,
            data_dir: data_dir.to_string_lossy().into_owned(),
        })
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

    let supervisor = Supervisor {
        config,
        events,
        wake,
        child: child.clone(),
        stopping: stopping.clone(),
        dropped: dropped.clone(),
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
}

impl Supervisor {
    fn run(self, mut commands: mpsc::Receiver<SidecarCommand>) {
        let mut backoff = Backoff::initial();
        loop {
            let (mut child, _guard) = match self.spawn_child() {
                Ok(spawned) => spawned,
                Err(error) => {
                    eprintln!("provider-sidecar: spawn failed: {error}");
                    self.emit_crash();
                    if self.stopping.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(backoff.duration());
                    backoff = backoff.bump();
                    continue;
                }
            };

            let stdin = child.stdin.take();
            let stdout = child.stdout.take();
            if stdin.is_none() || stdout.is_none() {
                eprintln!("provider-sidecar: child pipes unavailable");
                let _ = child.kill();
                let _ = child.wait();
                self.emit_crash();
                if self.stopping.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(backoff.duration());
                backoff = backoff.bump();
                continue;
            }

            if let Ok(mut guard) = self.child.lock() {
                *guard = Some(child);
            }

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
                    self.emit_crash();
                    break;
                }
            };

            if let Some(stdout) = stdout {
                let mut reader = IpcReader::new(BufReader::new(stdout));
                loop {
                    match reader.next_event() {
                        Ok(Some(event)) => {
                            if !self.send(event) {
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
                    self.emit_crash();
                    break;
                }
            }

            if let Ok(mut guard) = self.child.lock()
                && let Some(mut child) = guard.take()
            {
                let _ = child.wait();
            }

            // L5: the crash event is scoped to this platform only; the core
            // reducer decides the auth slot.
            self.emit_crash();
            if self.stopping.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(backoff.duration());
            backoff = backoff.bump();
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
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(win32_job::CREATE_NO_WINDOW);
        }
        #[cfg(target_os = "linux")]
        {
            linux_job::configure(&mut command);
            linux_job::install_pdeathsig(&mut command);
        }

        let child = command
            .spawn()
            .map_err(|error| SidecarError::Io(error.to_string()))?;

        #[cfg(windows)]
        let guard = {
            let job =
                win32_job::JobObject::new().map_err(|error| SidecarError::Io(error.to_string()))?;
            job.assign(&child)
                .map_err(|error| SidecarError::Io(error.to_string()))?;
            LifecycleGuard { _job: job }
        };
        #[cfg(not(windows))]
        let guard = LifecycleGuard;

        Ok((child, guard))
    }

    fn send(&self, event: ProviderEvent) -> bool {
        let event = normalize_auth_event(event);
        if self.events.blocking_send(event).is_err() {
            return false;
        }
        (self.wake)();
        true
    }

    fn emit_crash(&self) {
        // The direct auth transition mirrors `wa_sidecar_crash`; the
        // SidecarCrashed event is the L5 fault signal the core reducer handles.
        let _ = self.events.blocking_send(ProviderEvent::AuthChanged {
            platform: self.config.platform,
            state: whatsapp_auth_on_crash(),
            detail: None,
        });
        let _ = self.events.blocking_send(ProviderEvent::SidecarCrashed {
            platform: self.config.platform,
        });
        (self.wake)();
    }
}

/// Mirrors the QR auth laws in `spec/LAWS.bend`: the only WhatsApp auth states
/// the supervisor can pass upward on the QR path are the ones the laws define.
fn normalize_auth_event(event: ProviderEvent) -> ProviderEvent {
    match event {
        ProviderEvent::AuthChanged {
            platform: Platform::WhatsApp,
            state: AuthState::WaitingForQr,
            detail,
        } => ProviderEvent::AuthChanged {
            platform: Platform::WhatsApp,
            state: whatsapp_auth_on_start(),
            detail,
        },
        ProviderEvent::AuthChanged {
            platform: Platform::WhatsApp,
            state: AuthState::Connected,
            detail,
        } => ProviderEvent::AuthChanged {
            platform: Platform::WhatsApp,
            state: whatsapp_auth_on_pair_success(),
            detail,
        },
        other => other,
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
