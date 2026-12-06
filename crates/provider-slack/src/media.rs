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
use std::path::Path;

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
        let cap = media.kind.max_download_bytes();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(120)))
            .build()
            .into();
        let response = agent
            .get(url)
            .header("Authorization", format!("Bearer {}", self.token))
            .call()
            .map_err(|error| MediaError::Failed(describe(error)))?;
        let mut body = response.into_body();
        let bytes = body
            .with_config()
            .limit(cap.saturating_add(1))
            .read_to_vec()
            .map_err(|error| MediaError::Failed(describe(error)))?;
        let size = bytes.len() as u64;
        if size > cap {
            return Err(MediaError::TooLarge { kind: media.kind });
        }
        progress(0, size);
        std::fs::write(destination, &bytes).map_err(|error| MediaError::Io(error.to_string()))?;
        progress(size, size);
        Ok(size)
    }
}

/// Error text without any header, token or query string.
fn describe(error: ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(status) => format!("Slack media HTTP {status}"),
        _ => String::from("Slack media request failed"),
    }
}
