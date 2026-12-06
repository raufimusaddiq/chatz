//! Field logs for the sidecars (T-33).
//!
//! The release GUI has no console. The child's stderr is piped to a reader
//! thread that passes EVERY line through `redact_log_line` and writes it to a
//! size-capped rotating file under the app data dir. Provider/sync events go to
//! a matching app log. Message bodies, tokens, cookies, keys, QR/pairing
//! payloads, node dumps and full phone/LID JIDs never reach a log file.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use chat_core::{ProviderEvent, SyncPhase};

/// One log file may grow to 5 MB before it rotates.
pub const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Rotated files kept beside the live one (`x.log.1`, `x.log.2`).
pub const LOG_KEEP: usize = 3;
/// A single stderr line is truncated to this before redaction.
const MAX_LINE_BYTES: usize = 64 * 1024;

/// A phone-like digit run keeps at most its last two digits. Shorter runs are
/// not phone numbers and pass through unchanged. Mirrors `redacted_phone` in
/// `spec/LAWS.bend`.
///
/// LAW: log_redaction_phone_keeps_suffix
/// LAW: log_redaction_phone_hides_prefix
pub fn redact_phone(raw: &str) -> String {
    let digits: Vec<char> = raw.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 7 {
        return raw.to_owned();
    }
    let suffix: String = digits.iter().rev().take(2).rev().collect();
    format!("+***{suffix}")
}

/// Tokens, cookies, keys and long payloads are never echoed, not even
/// partially. Mirrors `redact_token` in `spec/LAWS.bend`.
///
/// LAW: log_redaction_token_never_echoed
pub fn redact_token(_raw: &str) -> String {
    String::from("***")
}

/// A JID keeps only its server: the user part is a phone number or a LID.
/// Mirrors `redacted_jid` in `spec/LAWS.bend`.
///
/// LAW: log_redaction_jid_keeps_server
/// LAW: log_redaction_jid_hides_user
pub fn redact_jid(raw: &str) -> String {
    match raw.split_once('@') {
        Some((_, server)) => format!("***@{server}"),
        None => redact_phone(raw),
    }
}

/// A QR or pairing payload is never written. Mirrors `redacted_qr` in
/// `spec/LAWS.bend`.
///
/// LAW: log_redaction_qr_never_echoed
pub fn redact_qr(_raw: &str) -> String {
    String::from("[redacted qr/pairing event]")
}

/// One log line with QR/pairing payloads, JID user parts, phone-like runs and
/// long secret-like tokens masked. Called before every file write, including a
/// provider `detail`.
pub fn redact_log_line(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    if lower.contains("qr code")
        || lower.contains("pairing code")
        || lower.contains("pair-code")
        || lower.contains("qr payload")
    {
        return redact_qr(line);
    }
    let mut out = String::with_capacity(line.len());
    let mut word = String::new();
    for ch in line.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '_' | '-' | '/' | '=' | '@' | '.') {
            word.push(ch);
        } else {
            push_redacted(&mut out, &mut word);
            out.push(ch);
        }
    }
    push_redacted(&mut out, &mut word);
    out
}

fn push_redacted(out: &mut String, word: &mut String) {
    if word.is_empty() {
        return;
    }
    let digits = word.chars().filter(char::is_ascii_digit).count();
    if word.contains('@') {
        out.push_str(&redact_jid(word));
    } else if digits >= 7 {
        out.push_str(&redact_phone(word));
    } else if word.len() >= 24 {
        out.push_str(&redact_token(word));
    } else {
        out.push_str(word);
    }
    word.clear();
}

fn rotated_path(base: &Path, index: usize) -> PathBuf {
    let mut name: OsString = base
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| OsString::from("sidecar.log"));
    name.push(format!(".{index}"));
    base.with_file_name(name)
}

fn rotate_files(path: &Path) {
    for index in (1..LOG_KEEP).rev() {
        let from = rotated_path(path, index);
        let to = rotated_path(path, index + 1);
        let _ = fs::remove_file(&to);
        let _ = fs::rename(&from, &to);
    }
    let first = rotated_path(path, 1);
    let _ = fs::remove_file(&first);
    let _ = fs::rename(path, &first);
}

fn open_append(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// A rotating appender that enforces the cap while writing, so a 30k-message
/// import cannot grow the file past `LOG_MAX_BYTES` between spawns.
#[derive(Debug)]
pub struct LogSink {
    path: PathBuf,
    file: Option<File>,
    written: u64,
}

impl LogSink {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let over = fs::metadata(path).map(|meta| meta.len() >= LOG_MAX_BYTES).unwrap_or(false);
        if over {
            rotate_files(path);
        }
        let written = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(open_append(path)?),
            written,
        })
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        if let Some(mut file) = self.file.take() {
            let _ = file.flush();
        }
        rotate_files(&self.path);
        self.file = Some(open_append(&self.path)?);
        self.written = 0;
        Ok(())
    }

    pub fn write_line(&mut self, line: &str) {
        if self.written >= LOG_MAX_BYTES && self.rotate().is_err() {
            return;
        }
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if writeln!(file, "{line}").is_ok() {
            let _ = file.flush();
            self.written = self
                .written
                .saturating_add(u64::try_from(line.len()).unwrap_or(0))
                .saturating_add(1);
        }
    }
}

/// Drains the child's stderr on its own thread. The OS pipe provides
/// backpressure; every complete line is redacted before it is written.
pub fn spawn_redacting_stderr(stderr: std::process::ChildStderr, path: PathBuf) {
    std::thread::spawn(move || {
        let Ok(mut sink) = LogSink::open(&path) else {
            return;
        };
        let mut reader = BufReader::new(stderr);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(_) => {
                    raw.truncate(MAX_LINE_BYTES);
                    let text = String::from_utf8_lossy(&raw);
                    let line = text.trim_end_matches(['\r', '\n']);
                    sink.write_line(&redact_log_line(line));
                }
                Err(_) => break,
            }
        }
    });
}

/// Appends one redacted app-log line for a provider/sync event. Message bodies,
/// rooms and typing are intentionally not logged.
pub fn log_event(path: &Path, event: &ProviderEvent) {
    let line = match event {
        ProviderEvent::AuthChanged {
            platform,
            state,
            detail,
            ..
        } => format!(
            "auth {platform:?} {state:?} {}",
            detail.as_deref().map(redact_log_line).unwrap_or_default()
        ),
        ProviderEvent::SyncProgress {
            platform,
            phase,
            done,
            total,
        } => format!("sync {platform:?} {} {done}/{total:?}", phase_name(*phase)),
        ProviderEvent::HistoryFetchDone {
            platform,
            room_id,
            rows,
        } => format!(
            "history_fetch_done {platform:?} {} {rows} rows",
            redact_jid(room_id.as_str())
        ),
        ProviderEvent::SidecarCrashed { platform } => format!("crashed {platform:?}"),
        ProviderEvent::Notice { platform, text } => {
            format!("notice {platform:?} {}", redact_log_line(text))
        }
        _ => return,
    };
    if let Ok(mut sink) = LogSink::open(path) {
        sink.write_line(&format!("{} {}", timestamp_ms(), redact_log_line(&line)));
    }
}

fn phase_name(phase: SyncPhase) -> &'static str {
    match phase {
        SyncPhase::Connecting => "connecting",
        SyncPhase::Syncing => "syncing",
        SyncPhase::UpToDate => "up_to_date",
        SyncPhase::Error => "error",
    }
}

fn timestamp_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
