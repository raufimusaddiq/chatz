//! Telegram media: pure `MediaRef` extraction plus the live download adapter.
//!
//! Extraction is pure (no network, no session); `message_event` attaches the
//! result with `UnifiedMessage::set_media`. `TelegramFetcher` streams bytes
//! later through grammers, capped by the media kind.

use chat_core::{
    AvatarRef, MAX_AVATAR_BYTES, MediaError, MediaKind, MediaRef, MediaSource, MessageId,
    Platform, RoomId,
};
use grammers_client::media::{ChatPhoto, Document, Media, PhotoSize};
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::session::types::PeerRef;
use grammers_client::{Client, tl};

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

/// Extracts avatar metadata (plus optional stripped thumbnail bytes) from a
/// Telegram `UserProfilePhoto`. `Empty` returns `None`.
pub fn avatar_from_user_photo(
    owner: &RoomId,
    photo: &tl::enums::UserProfilePhoto,
) -> Option<(AvatarRef, Option<Vec<u8>>)> {
    match photo {
        tl::enums::UserProfilePhoto::Empty => None,
        tl::enums::UserProfilePhoto::Photo(photo) => Some((
            AvatarRef {
                platform: Platform::Telegram,
                owner: owner.clone(),
                version: photo.photo_id.to_string(),
                url: None,
            },
            photo.stripped_thumb.clone(),
        )),
    }
}

/// Extracts avatar metadata (plus optional stripped thumbnail bytes) from a
/// Telegram `ChatPhoto` (groups, supergroups, channels). `Empty` returns `None`.
pub fn avatar_from_chat_photo(
    owner: &RoomId,
    photo: &tl::enums::ChatPhoto,
) -> Option<(AvatarRef, Option<Vec<u8>>)> {
    match photo {
        tl::enums::ChatPhoto::Empty => None,
        tl::enums::ChatPhoto::Photo(photo) => Some((
            AvatarRef {
                platform: Platform::Telegram,
                owner: owner.clone(),
                version: photo.photo_id.to_string(),
                url: None,
            },
            photo.stripped_thumb.clone(),
        )),
    }
}

/// Extracts avatar metadata (`AvatarRef`, numeric `photo_id`, and optional
/// `stripped_thumb`) from a live grammers `Peer`.
pub fn peer_avatar(peer: &Peer) -> Option<(AvatarRef, i64, Option<Vec<u8>>)> {
    let owner = RoomId::new(peer.id().to_string());
    let (photo_id, stripped) = match peer {
        Peer::User(user) => {
            let photo = user.photo()?;
            (photo.photo_id, photo.stripped_thumb.clone())
        }
        Peer::Group(group) => {
            let photo = group.photo()?;
            (photo.photo_id, photo.stripped_thumb.clone())
        }
        Peer::Channel(channel) => {
            let photo = channel.photo()?;
            (photo.photo_id, photo.stripped_thumb.clone())
        }
        Peer::Community(community) => {
            let photo = community.photo()?;
            (photo.photo_id, photo.stripped_thumb.clone())
        }
    };
    Some((
        AvatarRef {
            platform: Platform::Telegram,
            owner,
            version: photo_id.to_string(),
            url: None,
        },
        photo_id,
        stripped,
    ))
}

/// Expands Telegram's headerless `stripped_thumb` (`[0x01, height, width, ...]`)
/// into a valid JPEG payload per <https://core.tlgr.org/api/files#stripped-thumbnails>.
/// Returns `None` for empty or unsupported payloads without panicking or slicing.
pub fn expand_stripped_thumb(bytes: &[u8]) -> Option<Vec<u8>> {
    let kind = *bytes.first()?;
    let height = *bytes.get(1)?;
    let width = *bytes.get(2)?;
    let scan = bytes.get(3..)?;
    if kind != 0x01 {
        return None;
    }
    const HEADER: [u8; 623] = [
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00,
        0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x28, 0x1c, 0x1e,
        0x23, 0x1e, 0x19, 0x28, 0x23, 0x21, 0x23, 0x2d, 0x2b, 0x28, 0x30, 0x3c, 0x64, 0x41,
        0x3c, 0x37, 0x37, 0x3c, 0x7b, 0x58, 0x5d, 0x49, 0x64, 0x91, 0x80, 0x99, 0x96, 0x8f,
        0x80, 0x8c, 0x8a, 0xa0, 0xb4, 0xe6, 0xc3, 0xa0, 0xaa, 0xda, 0xad, 0x8a, 0x8c, 0xc8,
        0xff, 0xcb, 0xda, 0xee, 0xf5, 0xff, 0xff, 0xff, 0x9b, 0xc1, 0xff, 0xff, 0xff, 0xfa,
        0xff, 0xe6, 0xfd, 0xff, 0xf8, 0xff, 0xdb, 0x00, 0x43, 0x01, 0x2b, 0x2d, 0x2d, 0x3c,
        0x35, 0x3c, 0x76, 0x41, 0x41, 0x76, 0xf8, 0xa5, 0x8c, 0xa5, 0xf8, 0xf8, 0xf8, 0xf8,
        0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8,
        0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8,
        0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8, 0xf8,
        0xf8, 0xf8, 0xf8, 0xf8, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x00, 0x00, 0x00, 0x03,
        0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xff, 0xc4, 0x00, 0x1f, 0x00,
        0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b,
        0xff, 0xc4, 0x00, 0xb5, 0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05,
        0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7d, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05,
        0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81,
        0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62,
        0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29,
        0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
        0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66,
        0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84,
        0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
        0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5,
        0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca,
        0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5,
        0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9,
        0xfa, 0xff, 0xc4, 0x00, 0x1f, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05,
        0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0xff, 0xc4, 0x00, 0xb5, 0x11, 0x00, 0x02, 0x01,
        0x02, 0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77, 0x00,
        0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61,
        0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23,
        0x33, 0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1,
        0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39,
        0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57,
        0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
        0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a,
        0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6,
        0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2,
        0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7,
        0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3,
        0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xff, 0xda, 0x00, 0x0c, 0x03, 0x01, 0x00,
        0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00,
    ];
    let mut out = Vec::with_capacity(HEADER.len() + scan.len() + 2);
    out.extend_from_slice(&HEADER);
    *out.get_mut(164)? = height;
    *out.get_mut(166)? = width;
    out.extend_from_slice(scan);
    out.extend_from_slice(&[0xff, 0xd9]);
    Some(out)
}

const AVATAR_REGISTRY_CAP: usize = 2048;

#[derive(Clone)]
struct AvatarEntry {
    peer: PeerRef,
    photo_id: i64,
    stripped_thumb: Option<Vec<u8>>,
}

fn avatar_registry() -> &'static std::sync::Mutex<std::collections::BTreeMap<String, AvatarEntry>> {
    static REGISTRY: std::sync::OnceLock<
        std::sync::Mutex<std::collections::BTreeMap<String, AvatarEntry>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::Mutex::new(std::collections::BTreeMap::new()))
}

/// Remembers the live peer reference + photo id so `TelegramFetcher` can
/// download the small (`big: false`) avatar when `AvatarQueue` asks for it.
pub fn remember_avatar(
    owner: &RoomId,
    peer: PeerRef,
    photo_id: i64,
    stripped_thumb: Option<Vec<u8>>,
) {
    let key = format!("avatar:{}:{photo_id}", owner.as_str());
    let Ok(mut map) = avatar_registry().lock() else {
        return;
    };
    map.insert(
        key,
        AvatarEntry {
            peer,
            photo_id,
            stripped_thumb,
        },
    );
    while map.len() > AVATAR_REGISTRY_CAP {
        let Some(oldest) = map.keys().next().cloned() else {
            break;
        };
        map.remove(&oldest);
    }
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
        if cancelled() {
            return Err(MediaError::Failed(String::from("cancelled")));
        }
        if variant == MediaVariant::Avatar {
            return self.fetch_avatar(media, destination, progress, cancelled);
        }
        if variant != MediaVariant::Full {
            return Err(MediaError::Failed(String::from(
                "Telegram thumbnails are delivered inline",
            )));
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

impl TelegramFetcher {
    /// Downloads the small (`big: false`) profile/chat photo via grammers,
    /// falling back to the inline `stripped_thumb` JPEG if the network
    /// download fails.
    fn fetch_avatar(
        &self,
        media: &chat_core::MediaRef,
        destination: &std::path::Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        let entry = avatar_registry()
            .lock()
            .ok()
            .and_then(|map| map.get(media.message_id.as_str()).cloned())
            .ok_or_else(|| {
                MediaError::Failed(String::from("Telegram avatar is not in the live registry"))
            })?;
        let location = ChatPhoto {
            raw: tl::enums::InputFileLocation::InputPeerPhotoFileLocation(
                tl::types::InputPeerPhotoFileLocation {
                    big: false,
                    peer: entry.peer.into(),
                    photo_id: entry.photo_id,
                },
            ),
        };
        let mut file =
            std::fs::File::create(destination).map_err(|error| MediaError::Io(error.to_string()))?;
        let mut download = self.client.iter_download(&location);
        let mut written = 0_u64;
        let result: Result<(), MediaError> = self.handle.block_on(async {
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
                if written > MAX_AVATAR_BYTES {
                    return Err(MediaError::TooLarge {
                        kind: MediaKind::Image,
                    });
                }
                std::io::Write::write_all(&mut file, &chunk)
                    .map_err(|error| MediaError::Io(error.to_string()))?;
                progress(written, written);
            }
            Ok(())
        });
        drop(file);
        match result {
            Ok(()) if written > 0 => {
                progress(written, written);
                Ok(written)
            }
            Ok(()) | Err(_) => {
                if let Some(thumb) = entry
                    .stripped_thumb
                    .as_deref()
                    .and_then(expand_stripped_thumb)
                {
                    let len = thumb.len() as u64;
                    if len <= MAX_AVATAR_BYTES {
                        std::fs::write(destination, &thumb)
                            .map_err(|error| MediaError::Io(error.to_string()))?;
                        progress(len, len);
                        return Ok(len);
                    }
                }
                let _ = std::fs::remove_file(destination);
                result.map(|()| 0).and_then(|_| {
                    Err(MediaError::Failed(String::from(
                        "Telegram avatar download was empty",
                    )))
                })
            }
        }
    }
}
