//! Sidecar media download adapter.
//!
//! WhatsApp/Instagram/Messenger media is decrypted by the Go sidecar's protocol
//! library. This adapter asks the sidecar to write one file to the cache's
//! `.tmp` path and waits for the atomic rename. The WhatsApp media key/hashes
//! ride in the command (never logged) so a download works after a restart and
//! without a live message object.

use std::fmt;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use chat_core::{
    MAX_AVATAR_BYTES, MediaError, MediaFetcher, MediaRef, MediaSource, MediaVariant, SidecarCommand,
};
use tokio::sync::mpsc;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Stateless `MediaFetcher` for HTTPS avatar URLs (WhatsApp/Instagram/Messenger).
#[derive(Debug, Default, Clone, Copy)]
pub struct AvatarUrlFetcher;

impl MediaFetcher for AvatarUrlFetcher {
    fn fetch(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        if variant != MediaVariant::Avatar {
            return Err(MediaError::Failed(String::from(
                "avatar URL fetcher only handles avatars",
            )));
        }
        fetch_avatar_url(media, destination, progress, cancelled)
    }
}

/// Downloads one public or pre-signed HTTPS avatar URL with a strict 512 KB
/// size cap. Never echoes the URL or query token in an error message.
pub fn fetch_avatar_url(
    media: &MediaRef,
    destination: &Path,
    progress: &mut dyn FnMut(u64, u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<u64, MediaError> {
    if cancelled() {
        return Err(MediaError::Failed(String::from("cancelled")));
    }
    let MediaSource::Url { url } = &media.source else {
        return Err(MediaError::Failed(String::from("avatar has no URL")));
    };
    if !url.starts_with("https://") {
        return Err(MediaError::Failed(String::from(
            "avatar URL must use https",
        )));
    }
    if media.size_bytes.is_some_and(|size| size > MAX_AVATAR_BYTES) {
        return Err(MediaError::TooLarge { kind: media.kind });
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();
    let response = agent
        .get(url)
        .call()
        .map_err(|error| MediaError::Failed(describe_ureq_error(error)))?;
    if !response.status().is_success() {
        return Err(MediaError::Failed(format!(
            "avatar HTTP {}",
            response.status().as_u16()
        )));
    }
    if let Some(mime) = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        && !mime.is_empty()
        && !mime.starts_with("image/")
        && mime != "application/octet-stream"
    {
        return Err(MediaError::Failed(format!(
            "avatar unexpected content type: {mime}"
        )));
    }
    let mut reader = response.into_body().into_reader();
    let mut file =
        std::fs::File::create(destination).map_err(|error| MediaError::Io(error.to_string()))?;
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        if cancelled() {
            drop(file);
            let _ = std::fs::remove_file(destination);
            return Err(MediaError::Failed(String::from("cancelled")));
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|error| MediaError::Failed(format!("avatar read: {error}")))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_AVATAR_BYTES {
            drop(file);
            let _ = std::fs::remove_file(destination);
            return Err(MediaError::TooLarge { kind: media.kind });
        }
        let Some(chunk) = buffer.get(..read) else {
            drop(file);
            let _ = std::fs::remove_file(destination);
            return Err(MediaError::Failed(String::from("avatar read slice")));
        };
        std::io::Write::write_all(&mut file, chunk)
            .map_err(|error| MediaError::Io(error.to_string()))?;
        progress(total, total);
    }
    drop(file);
    progress(total, total);
    Ok(total)
}

fn describe_ureq_error(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(status) => format!("avatar HTTP {status}"),
        _ => String::from("avatar request failed"),
    }
}

#[derive(Clone)]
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
        match variant {
            MediaVariant::Avatar => {
                return fetch_avatar_url(media, destination, progress, cancelled);
            }
            MediaVariant::Thumb => {
                return Err(MediaError::Failed(String::from(
                    "the sidecar ships thumbnails inline",
                )));
            }
            MediaVariant::Full => {}
        }
        if cancelled() {
            return Err(MediaError::Failed(String::from("cancelled")));
        }
        let cap = media.kind.max_download_bytes();
        if media.size_bytes.is_some_and(|size| size > cap) {
            return Err(MediaError::TooLarge { kind: media.kind });
        }
        let MediaSource::WhatsApp {
            direct_path,
            media_key,
            file_enc_sha256,
            file_sha256,
            file_length,
            media_type,
        } = &media.source
        else {
            return Err(MediaError::Failed(String::from(
                "sidecar media has no WhatsApp download fields",
            )));
        };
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
            max_bytes: cap,
            direct_path: direct_path.clone(),
            media_key: media_key.clone(),
            file_enc_sha256: file_enc_sha256.clone(),
            file_sha256: file_sha256.clone(),
            file_length: *file_length,
            media_type: media_type.clone(),
        };
        self.commands.blocking_send(command).map_err(|_| {
            MediaError::Failed(String::from("sidecar command queue is closed"))
        })?;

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

/// Late-bound [`SidecarFetcher`] populated once the lazy sidecar starts.
/// Avatars still download before the sidecar spawns via [`fetch_avatar_url`].
#[derive(Debug, Clone, Default)]
pub struct SidecarFetcherHandle {
    inner: std::sync::Arc<std::sync::Mutex<Option<SidecarFetcher>>>,
}

impl SidecarFetcherHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, fetcher: Option<SidecarFetcher>) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = fetcher;
        }
    }
}

impl MediaFetcher for SidecarFetcherHandle {
    fn fetch(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        let fetcher = self.inner.lock().ok().and_then(|guard| guard.clone());
        if let Some(fetcher) = fetcher {
            return fetcher.fetch(media, variant, destination, progress, cancelled);
        }
        if variant == MediaVariant::Avatar {
            return fetch_avatar_url(media, destination, progress, cancelled);
        }
        Err(MediaError::Failed(String::from(
            "sidecar is not running yet",
        )))
    }
}
