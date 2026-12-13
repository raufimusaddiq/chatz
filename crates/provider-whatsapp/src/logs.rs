//! Redacting logs + rotating file sink for native WhatsApp (`T-50`).
//!
//! Reuses [`provider_sidecar::logs`] (`redact_log_line`, `LogSink`, `log_event`)
//! so QR payloads, JID user parts, media keys, and message bodies never hit a
//! log file or stderr, matching T-33 parity.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use chat_core::ProviderEvent;
use log::{LevelFilter, Log, Metadata, Record};
use provider_sidecar::logs::{LogSink, log_event, redact_log_line};

static GLOBAL_NATIVE_SINK: OnceLock<Mutex<Option<Arc<Mutex<LogSink>>>>> = OnceLock::new();
static BRIDGE_INSTALLED: OnceLock<()> = OnceLock::new();

struct WhatsAppRustLogBridge;

impl Log for WhatsAppRustLogBridge {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let target = record.target();
        if !target.starts_with("whatsapp_rust")
            && !target.starts_with("wacore")
            && !target.starts_with("provider_whatsapp")
        {
            return;
        }
        let raw = format!("[{} {}] {}", record.level(), target, record.args());
        let clean = redact_log_line(&raw);
        write_to_global_sink(&clean);
    }

    fn flush(&self) {}
}

fn global_sink_slot() -> &'static Mutex<Option<Arc<Mutex<LogSink>>>> {
    GLOBAL_NATIVE_SINK.get_or_init(|| Mutex::new(None))
}

fn write_to_global_sink(clean_line: &str) {
    let sink = global_sink_slot()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(sink) = sink
        && let Ok(mut guard) = sink.lock()
    {
        guard.write_line(clean_line);
    }
}

/// Logs one redacted diagnostic line and records it into the rotating native
/// sink when configured.
#[derive(Clone, Default)]
pub struct NativeLogger {
    native_sink: Option<Arc<Mutex<LogSink>>>,
    app_log_path: Option<PathBuf>,
}

impl std::fmt::Debug for NativeLogger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeLogger")
            .field("has_native_sink", &self.native_sink.is_some())
            .field("app_log_path", &self.app_log_path)
            .finish()
    }
}

impl NativeLogger {
    /// Opens rotating `whatsapp-native.log` and `app.log` sinks under `logs_dir`
    /// and installs the global `log::Log` bridge once.
    pub fn open(logs_dir: Option<&Path>) -> Self {
        let Some(dir) = logs_dir else {
            return Self::default();
        };
        if std::fs::create_dir_all(dir).is_err() {
            return Self::default();
        }
        let native_path = dir.join("whatsapp-native.log");
        let app_log_path = dir.join("app.log");
        let native_sink = LogSink::open(&native_path)
            .ok()
            .map(|sink| Arc::new(Mutex::new(sink)));
        if let Some(sink) = native_sink.as_ref() {
            let mut slot = global_sink_slot()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *slot = Some(Arc::clone(sink));
        }
        if BRIDGE_INSTALLED.set(()).is_ok() {
            static BRIDGE: WhatsAppRustLogBridge = WhatsAppRustLogBridge;
            if log::set_logger(&BRIDGE).is_ok() {
                log::set_max_level(LevelFilter::Info);
            }
        }
        Self {
            native_sink,
            app_log_path: Some(app_log_path),
        }
    }

    /// Writes one line through [`redact_log_line`] to `whatsapp-native.log` (or
    /// `eprintln!` when running without a log directory).
    pub fn line(&self, raw: &str) {
        let clean = redact_log_line(raw);
        if let Some(sink) = self.native_sink.as_ref()
            && let Ok(mut guard) = sink.lock()
        {
            guard.write_line(&clean);
            return;
        }
        eprintln!("chatmux: {clean}");
    }

    /// Records one redacted `ProviderEvent` into `app.log` using
    /// [`provider_sidecar::logs::log_event`].
    pub fn event(&self, event: &ProviderEvent) {
        if let Some(path) = self.app_log_path.as_deref() {
            log_event(path, event);
        }
    }
}
