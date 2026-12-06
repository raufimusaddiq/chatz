//! Field logs for the sidecars (T-33).
//!
//! The release GUI has no console, so a child's stderr is written to a
//! size-capped rotating file under the app data dir. Provider/sync events are
//! appended to a matching app log. Every line passes `redact_log_line` first:
//! message bodies, tokens, cookies, keys and full phone numbers never reach a
//! log file.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chat_core::{ProviderEvent, SyncPhase};

/// One log file may grow to 5 MB before it rotates.
pub const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Rotated files kept beside the live one (`x.log.1`, `x.log.2`).
pub const LOG_KEEP: usize = 3;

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

/// Tokens, cookies and keys are never echoed, not even partially. Mirrors
/// `redact_token` in `spec/LAWS.bend`.
///
/// LAW: log_redaction_token_never_echoed
pub fn redact_token(_raw: &str) -> String {
    String::from("***")
}

/// One log line with phone-like runs and long secret-like tokens masked.
/// Called before every file write, including a provider `detail`.
pub fn redact_log_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut word = String::new();
    for ch in line.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '+' | '_' | '-' | '/' | '=') {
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
    let looks_secret = word.len() >= 24 && digits > 6;
    if digits >= 7 {
        out.push_str(&redact_phone(word));
    } else if looks_secret {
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

/// Opens a log for appending, rotating first when it reached `max_bytes`.
/// Rotation is lazy (on process start / first event) so no writer has to move
/// an open file.
pub fn open_rotated(path: &Path, max_bytes: u64) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let over = fs::metadata(path)
        .map(|meta| meta.len() >= max_bytes)
        .unwrap_or(false);
    if over {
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
    OpenOptions::new().create(true).append(true).open(path)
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
            room_id.as_str()
        ),
        ProviderEvent::SidecarCrashed { platform } => format!("crashed {platform:?}"),
        _ => return,
    };
    if let Ok(mut file) = open_rotated(path, LOG_MAX_BYTES) {
        let _ = writeln!(file, "{} {}", timestamp_ms(), redact_log_line(&line));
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
