//! Sidecar media download adapter.
//!
//! WhatsApp/Instagram/Messenger media is decrypted by the Go sidecar's protocol
//! library. This adapter asks the sidecar to write one file to the cache's
//! `.part` path and waits for the atomic rename, so no key material or bearer
//! token ever crosses the IPC boundary.

use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use chat_core::{MediaError, MediaFetcher, MediaRef, MediaVariant, SidecarCommand};
use tokio::sync::mpsc;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub struct SidecarFetcher {
    commands: mpsc::Sender<SidecarCommand>,
}

impl SidecarFetcher {
    pub fn new(commands: mpsc::Sender<SidecarCommand>) -> Self {
        Self { commands }
    }
}

impl fmt::Debug for SidecarFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SidecarFetcher").finish()
    }
}

impl MediaFetcher for SidecarFetcher {
    fn fetch(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        if variant != MediaVariant::Full {
            return Err(MediaError::Failed(String::from(
                "the sidecar ships thumbnails inline",
            )));
        }
        if cancelled() {
            return Err(MediaError::Failed(String::from("cancelled")));
        }
        let command = SidecarCommand::DownloadMedia {
            platform: media.platform,
            message_id: media.message_id.clone(),
            variant,
            dest: destination.display().to_string(),
            root: destination
                .parent()
                .and_then(|parent| parent.to_str())
                .unwrap_or_default()
                .to_owned(),
            max_bytes: media.kind.max_download_bytes(),
        };
        self.commands.blocking_send(command).map_err(|_| {
            MediaError::Failed(String::from("sidecar command queue is closed"))
        })?;

        let cap = media.kind.max_download_bytes();
        let start = Instant::now();
        loop {
            if cancelled() {
                let _ = std::fs::remove_file(destination);
                return Err(MediaError::Failed(String::from("cancelled")));
            }
            if let Ok(metadata) = std::fs::metadata(destination) {
                let size = metadata.len();
                if size > 0 {
                    if size > cap {
                        let _ = std::fs::remove_file(destination);
                        return Err(MediaError::TooLarge { kind: media.kind });
                    }
                    progress(size, size);
                    return Ok(size);
                }
            }
            if start.elapsed() > DOWNLOAD_TIMEOUT {
                return Err(MediaError::Failed(String::from(
                    "sidecar media download timed out",
                )));
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}
