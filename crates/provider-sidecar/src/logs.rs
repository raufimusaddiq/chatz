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

use chat_core::{AuthState, ProviderEvent, SyncPhase};

/// One log file may grow to 5 MB before it rotates.
pub const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Total files kept: the live file plus `x.log.1` and `x.log.2` (15 MB max).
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

/// WhatsApp's raw pairing ref is `<device-id>@<b64>,<b64>,<b64>`. It is not a
/// JID and is never written. Mirrors `redacted_qr_ref` in `spec/LAWS.bend`.
///
/// LAW: log_redaction_qr_ref_never_echoed
pub fn redact_qr_ref(_raw: &str) -> String {
    redact_qr(_raw)
}

/// Entropy run of >= 16 base64-ish chars never survives. Mirrors
/// `redacted_entropy` in `spec/LAWS.bend`.
///
/// LAW: log_redaction_base64_never_echoed
pub fn redact_entropy(raw: &str) -> String {
    redact_token(raw)
}

/// A WhatsApp pairing link masks everything after the `#`, so no ref, noise,
/// identity or client-type fragment survives. Mirrors `redacted_qr_ref`.
fn mask_after_hash(line: &str) -> String {
    match line.find('#') {
        Some(at) => format!("{}[redacted]", line.get(..at).unwrap_or("")),
        None => redact_qr_ref(line),
    }
}

fn is_run_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '_' | '-')
}

/// Masks only the user part of numeric JIDs, keeping the line readable:
/// `5511@s.whatsapp.net, 1203@g.us, 9988@lid` -> `***@server` each.
fn mask_jids(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        let Some(at) = rest.find('@') else {
            out.push_str(rest);
            break;
        };
        let (head, tail) = rest.split_at(at);
        let Some(after) = tail.get(1..) else {
            out.push_str(rest);
            break;
        };
        let server_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
            .unwrap_or(after.len());
        let server = after.get(..server_len).unwrap_or("");
        let digits_start = head.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
        let user = head.get(digits_start..).unwrap_or("");
        let known = !user.is_empty()
            && matches!(
                server,
                "s.whatsapp.net" | "lid" | "g.us" | "c.us" | "broadcast" | "newsletter"
            );
        if known {
            out.push_str(head.get(..digits_start).unwrap_or(""));
            let mut token = String::from(user);
            token.push('@');
            token.push_str(server);
            out.push_str(&redact_jid(&token));
            rest = after.get(server_len..).unwrap_or("");
        } else {
            out.push_str(head);
            out.push('@');
            rest = after;
        }
    }
    out
}

/// Replaces every high-entropy run anywhere in the line: >= 16 chars from
/// `[A-Za-z0-9+/=_-]` with both letters and digits, or base64-like (letters
/// plus `+ / = _ -`). Short words, JID servers and plain numbers stay.
fn mask_entropy(line: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    for ch in line.chars() {
        if is_run_char(ch) {
            run.push(ch);
        } else {
            flush_entropy(&mut out, &mut run);
            out.push(ch);
        }
    }
    flush_entropy(&mut out, &mut run);
    out
}

fn flush_entropy(out: &mut String, run: &mut String) {
    if run.is_empty() {
        return;
    }
    let has_alpha = run.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = run.chars().any(|c| c.is_ascii_digit());
    let has_upper = run.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = run.chars().any(|c| c.is_ascii_lowercase());
    let base64_like = run
        .chars()
        .any(|c| matches!(c, '+' | '/' | '=' | '_' | '-'));
    let mixed_case = has_upper && has_lower;
    let mask =
        run.len() >= 16 && ((has_alpha && has_digit) || (has_alpha && (base64_like || mixed_case)));
    if mask {
        out.push_str(&redact_entropy(run));
    } else {
        out.push_str(run);
    }
    run.clear();
}

/// Masks phone-like digit runs (>= 7 digits) anywhere in the line.
fn mask_phone_runs(line: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    for ch in line.chars() {
        if ch.is_ascii_digit() || ch == '+' || ch == '-' {
            run.push(ch);
        } else {
            flush_phone(&mut out, &mut run);
            out.push(ch);
        }
    }
    flush_phone(&mut out, &mut run);
    out
}

fn flush_phone(out: &mut String, run: &mut String) {
    if run.is_empty() {
        return;
    }
    let digits = run.chars().filter(char::is_ascii_digit).count();
    if digits >= 7 {
        out.push_str(&redact_phone(run));
    } else {
        out.push_str(run);
    }
    run.clear();
}

/// One log line with QR/pairing payloads, JID user parts, phone-like runs and
/// high-entropy base64 tokens masked. Called before every file write, including
/// a provider `detail`.
///
/// LAW: log_redaction_token_never_echoed
pub fn redact_log_line(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    if lower.contains("wa.me/settings/linked_devices") || line.contains("#2@") {
        return mask_after_hash(line);
    }
    if lower.contains("qr code")
        || lower.contains("pairing code")
        || lower.contains("pair-code")
        || lower.contains("qr payload")
        || lower.contains("waiting_for_qr")
    {
        return redact_qr(line);
    }
    // Any line that names a token/secrets field is masked whole.
    if lower.contains("token") {
        return redact_token(line);
    }
    let jids_masked = mask_jids(line);
    let entropy_masked = mask_entropy(&jids_masked);
    mask_phone_runs(&entropy_masked)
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
    // Keep exactly LOG_KEEP files total: base + .1 + .2 at 5 MB each.
    let _ = fs::remove_file(rotated_path(path, LOG_KEEP - 1));
    for index in (1..LOG_KEEP.saturating_sub(1)).rev() {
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
        } => {
            // Never persist a pairing/QR detail: the UI receives it in memory,
            // the log only records the state name.
            let detail = match state {
                AuthState::WaitingForQr
                | AuthState::WaitingForPhone
                | AuthState::WaitingForUsername
                | AuthState::WaitingForCode
                | AuthState::WaitingForPassword
                | AuthState::WaitingForCookies
                | AuthState::Submitting => String::new(),
                _ => detail
                    .as_deref()
                    .map(redact_log_line)
                    .unwrap_or_default(),
            };
            format!("auth {platform:?} {state:?} {detail}")
        }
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
