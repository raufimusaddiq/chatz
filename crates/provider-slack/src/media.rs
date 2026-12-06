//! Slack `MediaRef` extraction from `files[]`.
//!
//! The private download URL is stored without credentials; the Slack fetcher
//! adds `Authorization: Bearer <token>` at download time, so a token never
//! lands in a URL, a log or an error.

use chat_core::{
    MediaError, MediaFetcher, MediaKind, MediaRef, MediaSource, MediaVariant, MessageId, Platform,
    RoomId,
};
use slack_morphism::prelude::*;

use std::fmt;
use std::io::Read;
use std::path::Path;

/// Hosts that may ever receive Slack's bearer token. Private file URLs live on
/// `files.slack.com` (or a workspace subdomain) and Slack may redirect to
/// `*.slack-edge.com`; nothing else is allowed.
///
/// LAW: slack_token_host_allowlist
/// LAW: slack_token_host_allowed
pub fn slack_url_allowed(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "files.slack.com"
        || host.ends_with(".slack.com")
        || host.ends_with(".slack-edge.com")
}

/// Picks the first downloadable file of a message. Slack allows several, but a
/// `MediaRef` is one attachment per message.
pub fn media_ref(
    platform: Platform,
    room_id: &RoomId,
    message_id: &MessageId,
    files: Option<&[SlackFile]>,
) -> Option<MediaRef> {
    let file = files?.iter().find(|file| {
        file.url_private_download.is_some() || file.url_private.is_some()
    })?;
    let url = file
        .url_private_download
        .as_ref()
        .or(file.url_private.as_ref())?
        .to_string();
    let mime = file.mimetype.as_ref().map(|mime| mime.0.clone());
    let filetype = file.filetype.as_ref().map(|kind| kind.0.as_str());
    Some(MediaRef {
        platform,
        room_id: room_id.clone(),
        message_id: message_id.clone(),
        kind: kind_of(mime.as_deref(), filetype),
        mime,
        size_bytes: None,
        width: None,
        height: None,
        duration_ms: None,
        file_name: file.name.clone(),
        thumbnail: None,
        source: MediaSource::Url { url },
    })
}

fn kind_of(mime: Option<&str>, filetype: Option<&str>) -> MediaKind {
    let mime = mime.unwrap_or("");
    if mime.starts_with("image/") {
        return MediaKind::Image;
    }
    if mime.starts_with("video/") {
        return MediaKind::Video;
    }
    if mime.starts_with("audio/") {
        return MediaKind::Audio;
    }
    match filetype {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "heic") => MediaKind::Image,
        Some("mp4" | "mov" | "webm" | "mkv") => MediaKind::Video,
        Some("mp3" | "m4a" | "wav" | "ogg" | "aac") => MediaKind::Audio,
        _ => MediaKind::File,
    }
}

/// Downloads Slack `url_private` files. The bearer token is only ever placed in
/// an `Authorization` header: never in the URL, a log line or an error string.
pub struct SlackFetcher {
    token: String,
}

impl SlackFetcher {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
        }
    }
}

impl fmt::Debug for SlackFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlackFetcher")
            .field("token", &"<redacted>")
            .finish()
    }
}

impl MediaFetcher for SlackFetcher {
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
                "Slack only exposes the full file",
            )));
        }
        if cancelled() {
            return Err(MediaError::Failed(String::from("cancelled")));
        }
        let MediaSource::Url { url } = &media.source else {
            return Err(MediaError::Failed(String::from(
                "Slack media has no private URL",
            )));
        };
        // The header is only added after the URL passes the host allowlist.
        if !slack_url_allowed(url) {
            return Err(MediaError::Failed(String::from(
                "Slack URL host is not allowlisted",
            )));
        }
        let cap = media.kind.max_download_bytes();
        if media.size_bytes.is_some_and(|size| size > cap) {
            return Err(MediaError::TooLarge { kind: media.kind });
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(120)))
            // Never follow a redirect: a hop could leave the allowlist with the
            // Authorization header attached. A 3xx is treated as failure.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build()
            .into();
        let response = agent
            .get(url)
            .header("Authorization", format!("Bearer {}", self.token))
            .call()
            .map_err(|error| MediaError::Failed(describe(error)))?;
        if !response.status().is_success() {
            return Err(MediaError::Failed(format!(
                "Slack media HTTP {}",
                response.status().as_u16()
            )));
        }
        let mut reader = response.into_body().into_reader();
        let mut file = std::fs::File::create(destination)
            .map_err(|error| MediaError::Io(error.to_string()))?;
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
                .map_err(|error| MediaError::Failed(format!("Slack media read: {error}")))?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(read as u64);
            if total > cap {
                drop(file);
                let _ = std::fs::remove_file(destination);
                return Err(MediaError::TooLarge { kind: media.kind });
            }
            let Some(chunk) = buffer.get(..read) else {
                drop(file);
                let _ = std::fs::remove_file(destination);
                return Err(MediaError::Failed(String::from("Slack media read")));
            };
            std::io::Write::write_all(&mut file, chunk)
                .map_err(|error| MediaError::Io(error.to_string()))?;
            progress(total, media.size_bytes.unwrap_or(total).max(total));
        }
        drop(file);
        progress(total, media.size_bytes.unwrap_or(total).max(total));
        Ok(total)
    }
}

/// Error text without any header, token or query string.
fn describe(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(status) => format!("Slack media HTTP {status}"),
        _ => String::from("Slack media request failed"),
    }
}
