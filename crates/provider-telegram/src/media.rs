//! Telegram media: pure `MediaRef` extraction plus the live download adapter.
//!
//! Extraction is pure (no network, no session); `message_event` attaches the
//! result with `UnifiedMessage::set_media`. `TelegramFetcher` streams bytes
//! later through grammers, capped by the media kind.

use chat_core::{MediaKind, MediaRef, MediaSource, MessageId, Platform, RoomId};
use grammers_client::media::{Document, Media, PhotoSize};
use grammers_client::message::Message;
use grammers_client::Client;

/// Extracts the attachment of one message. Text-only and unsupported media
/// (polls, locations) return `None`.
pub fn media_ref(message: &Message) -> Option<MediaRef> {
    let media = message.media()?;
    let room_id = RoomId::new(message.peer_id().to_string());
    let message_id = MessageId::new(message.id().to_string());
    let (kind, mime, size_bytes, width, height, duration_ms, file_name, thumbnail) = match media {
        Media::Photo(photo) => {
            let thumbs = photo.thumbs();
            let (width, height) = photo_dims(&thumbs);
            (
                MediaKind::Image,
                Some(String::from("image/jpeg")),
                photo.size().map(|size| size as u64),
                width,
                height,
                None,
                None,
                inline_thumbnail(&thumbs),
            )
        }
        Media::Sticker(sticker) => document_fields(&sticker.document, MediaKind::Sticker),
        Media::Document(document) => {
            let kind = document_kind(&document);
            document_fields(&document, kind)
        }
        _ => return None,
    };
    Some(MediaRef {
        platform: Platform::Telegram,
        room_id,
        message_id: message_id.clone(),
        kind,
        mime,
        size_bytes,
        width,
        height,
        duration_ms,
        file_name,
        thumbnail,
        source: MediaSource::Handle {
            locator: format!("tg:{}", message_id.as_str()),
        },
    })
}

type Fields = (
    MediaKind,
    Option<String>,
    Option<u64>,
    Option<u32>,
    Option<u32>,
    Option<u64>,
    Option<String>,
    Option<Vec<u8>>,
);

fn document_fields(document: &Document, kind: MediaKind) -> Fields {
    let thumbs = document.thumbs();
    let (width, height) = photo_dims(&thumbs);
    (
        kind,
        document.mime_type().map(str::to_owned),
        document.size().map(|size| size as u64),
        width,
        height,
        document
            .duration()
            .map(|seconds| (seconds.max(0.0) * 1000.0) as u64),
        document.name().map(str::to_owned),
        inline_thumbnail(&thumbs),
    )
}

fn document_kind(document: &Document) -> MediaKind {
    let mime = document.mime_type().unwrap_or("");
    if mime.starts_with("video/") {
        return MediaKind::Video;
    }
    if mime.starts_with("image/") {
        return MediaKind::Image;
    }
    if mime.starts_with("audio/") {
        // Telegram voice notes are audio with a duration and no file name.
        return if document.name().is_none() && document.duration().is_some() {
            MediaKind::Voice
        } else {
            MediaKind::Audio
        };
    }
    MediaKind::File
}

fn photo_dims(thumbs: &[PhotoSize]) -> (Option<u32>, Option<u32>) {
    thumbs
        .iter()
        .filter_map(|thumb| match thumb {
            PhotoSize::Size(size) => Some((size.width, size.height)),
            PhotoSize::Cached(size) => Some((size.width, size.height)),
            PhotoSize::Progressive(size) => Some((size.width, size.height)),
            PhotoSize::Empty(_) | PhotoSize::Stripped(_) | PhotoSize::Path(_) => None,
        })
        .max_by_key(|(width, height)| i64::from(*width) * i64::from(*height))
        .map(|(width, height)| {
            (
                u32::try_from(width.max(0)).ok(),
                u32::try_from(height.max(0)).ok(),
            )
        })
        .unwrap_or((None, None))
}

fn inline_thumbnail(thumbs: &[PhotoSize]) -> Option<Vec<u8>> {
    thumbs.iter().find_map(|thumb| match thumb {
        PhotoSize::Cached(size) if !size.bytes.is_empty() => Some(size.bytes.clone()),
        PhotoSize::Stripped(size) if !size.bytes.is_empty() => Some(size.bytes.clone()),
        _ => None,
    })
}

const MEDIA_REGISTRY_CAP: usize = 512;

fn registry() -> &'static std::sync::Mutex<std::collections::BTreeMap<String, Media>> {
    static REGISTRY: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<String, Media>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

/// Keeps the live grammers `Media` for recent messages so the download service
/// can fetch it later. The `MediaRef` itself stays serializable; grammers types
/// are not. Bounded so a long session cannot grow without limit.
pub fn remember(message: &Message) {
    let Some(media) = message.media() else {
        return;
    };
    let Ok(mut map) = registry().lock() else {
        return;
    };
    map.insert(message.id().to_string(), media);
    while map.len() > MEDIA_REGISTRY_CAP {
        let Some(oldest) = map.keys().next().cloned() else {
            break;
        };
        map.remove(&oldest);
    }
}

/// Downloads Telegram media through the live grammers client. The worker thread
/// is not a Tokio thread, so `Handle::block_on` drives the provider runtime.
#[derive(Clone)]
pub struct TelegramFetcher {
    client: Client,
    handle: tokio::runtime::Handle,
}

impl TelegramFetcher {
    pub fn new(client: Client, handle: tokio::runtime::Handle) -> Self {
        Self { client, handle }
    }
}

impl std::fmt::Debug for TelegramFetcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramFetcher").finish()
    }
}

impl chat_core::MediaFetcher for TelegramFetcher {
    fn fetch(
        &self,
        media: &chat_core::MediaRef,
        variant: chat_core::MediaVariant,
        destination: &std::path::Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, chat_core::MediaError> {
        use chat_core::{MediaError, MediaVariant};
        if variant != MediaVariant::Full {
            return Err(MediaError::Failed(String::from(
                "Telegram thumbnails are delivered inline",
            )));
        }
        if cancelled() {
            return Err(MediaError::Failed(String::from("cancelled")));
        }
        let media_object = registry()
            .lock()
            .ok()
            .and_then(|map| map.get(media.message_id.as_str()).cloned())
            .ok_or_else(|| {
                MediaError::Failed(String::from("Telegram media is no longer in the live registry"))
            })?;
        let cap = media.kind.max_download_bytes();
        if media.size_bytes.is_some_and(|size| size > cap) {
            return Err(MediaError::TooLarge { kind: media.kind });
        }
        let total = media.size_bytes.unwrap_or(0);
        progress(0, total);
        let mut file =
            std::fs::File::create(destination).map_err(|error| MediaError::Io(error.to_string()))?;
        let mut download = self.client.iter_download(&media_object);
        let mut written = 0_u64;
        let result: Result<(), chat_core::MediaError> = self.handle.block_on(async {
            loop {
                if cancelled() {
                    return Err(MediaError::Failed(String::from("cancelled")));
                }
                let chunk = download
                    .next()
                    .await
                    .map_err(|error| MediaError::Failed(error.to_string()))?;
                let Some(chunk) = chunk else {
                    break;
                };
                written = written.saturating_add(chunk.len() as u64);
                if written > cap {
                    return Err(MediaError::TooLarge { kind: media.kind });
                }
                std::io::Write::write_all(&mut file, &chunk)
                    .map_err(|error| MediaError::Io(error.to_string()))?;
                progress(written, total.max(written));
            }
            Ok(())
        });
        if let Err(error) = result {
            drop(file);
            let _ = std::fs::remove_file(destination);
            return Err(error);
        }
        drop(file);
        progress(written, total.max(written));
        Ok(written)
    }
}
