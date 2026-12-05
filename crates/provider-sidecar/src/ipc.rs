//! Bounded NDJSON reader and command writer for the Go sidecar.
//!
//! BLUEPRINT 7D: a malformed or oversized line must never make the reader grow
//! without bound. A line longer than [`MAX_IPC_LINE_BYTES`] is consumed and
//! discarded in fixed-size chunks, then counted; it is never buffered.

use std::io::{self, BufRead, Write};

use chat_core::{ProviderEvent, SidecarCommand};

/// Mirrors `maxLineBytes` in `sidecar-go/main.go`.
pub const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;

/// Mirrors `ipc_line_fits` in `spec/LAWS.bend`: a line is accepted only when
/// its byte length is at most [`MAX_IPC_LINE_BYTES`].
///
/// LAW: ipc_line_at_limit_fits
/// LAW: ipc_line_under_limit_fits
/// LAW: ipc_line_over_limit_dropped
pub fn line_fits(len: usize) -> bool {
    len <= MAX_IPC_LINE_BYTES
}

/// A bounded NDJSON reader over the sidecar's stdout.
#[derive(Debug)]
pub struct IpcReader<R> {
    inner: R,
    dropped: u64,
}

impl<R> IpcReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, dropped: 0 }
    }

    /// Oversized or unparseable lines dropped so far.
    pub fn dropped_lines(&self) -> u64 {
        self.dropped
    }
}

impl<R: BufRead> IpcReader<R> {
    /// Returns the next valid [`ProviderEvent`], skipping any oversized or bad
    /// lines. `Ok(None)` means the sidecar closed stdout.
    pub fn next_event(&mut self) -> io::Result<Option<ProviderEvent>> {
        loop {
            let mut line: Vec<u8> = Vec::new();
            let mut oversized = false;
            let mut eof = false;

            loop {
                let available = match self.inner.fill_buf() {
                    Ok(buffer) => buffer,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                };
                if available.is_empty() {
                    eof = true;
                    break;
                }
                let newline = available.iter().position(|byte| *byte == b'\n');
                let take = newline.unwrap_or(available.len());
                if !oversized && take > 0 {
                    if !line_fits(line.len().saturating_add(take)) {
                        // Drop everything buffered for this line and keep
                        // consuming, without allocating the rest of it.
                        oversized = true;
                        line = Vec::new();
                    } else if let Some(chunk) = available.get(..take) {
                        line.extend_from_slice(chunk);
                    }
                }
                self.inner
                    .consume(take.saturating_add(usize::from(newline.is_some())));
                if newline.is_some() {
                    break;
                }
            }

            if oversized {
                self.dropped = self.dropped.saturating_add(1);
                eprintln!(
                    "provider-sidecar: dropped oversized IPC line (> {MAX_IPC_LINE_BYTES} bytes)"
                );
                continue;
            }
            if eof && line.is_empty() {
                return Ok(None);
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if eof {
                    return Ok(None);
                }
                continue;
            }
            match serde_json::from_slice::<ProviderEvent>(&line) {
                Ok(event) => return Ok(Some(event)),
                Err(error) => {
                    eprintln!("provider-sidecar: dropping unparseable IPC line: {error}");
                    if eof {
                        return Ok(None);
                    }
                }
            }
        }
    }
}

/// Writes one command as a single NDJSON line and flushes it.
pub fn write_command<W: Write>(writer: &mut W, command: &SidecarCommand) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, command).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}
