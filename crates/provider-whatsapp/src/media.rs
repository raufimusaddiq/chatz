//! Native WhatsApp media: `MediaRef` extraction, streaming capped decryption,
//! thumbnail/avatar handling, and encrypted document upload (`T-50`).

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chat_core::{
    MAX_AVATAR_BYTES, MediaError, MediaFetcher, MediaKind, MediaRef, MediaSource, MediaVariant,
    MessageContent, MessageId, MessageStatus, Platform, ProviderEvent, RoomId, UnifiedMessage,
};
use provider_sidecar::media::fetch_avatar_url;
use tokio::runtime::Handle;
use whatsapp_rust::download::{DownloadLimits, DownloadParams, DownloadWriter, MediaType};
use whatsapp_rust::prelude::*;
use whatsapp_rust::upload::UploadOptions;

const DOWNLOAD_CANCEL_POLL: Duration = Duration::from_millis(50);

/// Decodes WhatsApp base64 digest/key strings; returns an opaque error (no key material echoed).
fn decode_32_bytes(encoded: &str, label: &str) -> Result<[u8; 32], MediaError> {
    let bytes = BASE64
        .decode(encoded.trim())
        .map_err(|_| MediaError::Failed(format!("invalid {label} encoding")))?;
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| MediaError::Failed(format!("invalid {label} length")))?;
    Ok(array)
}

fn map_media_type(kind: &str) -> Result<MediaType, MediaError> {
    match kind {
        "image" => Ok(MediaType::Image),
        "video" => Ok(MediaType::Video),
        "audio" => Ok(MediaType::Audio),
        "voice" => Ok(MediaType::Ptt),
        "sticker" => Ok(MediaType::Sticker),
        "document" | "file" => Ok(MediaType::Document),
        other => Err(MediaError::Failed(format!(
            "unsupported WhatsApp media type: {other}"
        ))),
    }
}

/// Validates a cache destination path before touching disk. Relative/parent
/// traversal components are always rejected, and when `cache_root` is given the
/// canonical/prefix root is enforced.
pub fn validate_cache_destination(
    destination: &Path,
    cache_root: Option<&Path>,
) -> Result<(), MediaError> {
    if destination
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(MediaError::EscapedCache);
    }
    if let Some(root) = cache_root {
        let abs_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let parent = destination.parent().unwrap_or(destination);
        let abs_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if !abs_parent.starts_with(&abs_root) {
            return Err(MediaError::EscapedCache);
        }
    }
    Ok(())
}

/// Temporary sidecar path in the same directory as `destination` so renames are atomic.
pub fn atomic_temp_path(destination: &Path) -> PathBuf {
    let mut os = destination.as_os_str().to_os_string();
    os.push(".wa-tmp");
    PathBuf::from(os)
}

/// Streaming writer that enforces T-32 byte caps during decryption while
/// tracking written bytes into `File`, without buffering the whole payload in RAM.
#[derive(Debug)]
pub struct CappedAtomicWriter {
    file: File,
    limit: u64,
    written: u64,
    exceeded: Arc<AtomicBool>,
    kind: MediaKind,
}

impl CappedAtomicWriter {
    pub fn create(
        path: &Path,
        limit: u64,
        kind: MediaKind,
        exceeded: Arc<AtomicBool>,
    ) -> Result<Self, MediaError> {
        let _ = std::fs::remove_file(path);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| MediaError::Io(error.to_string()))?;
        Ok(Self {
            file,
            limit,
            written: 0,
            exceeded,
            kind,
        })
    }

    pub fn into_inner(self) -> File {
        self.file
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Relaxed)
    }

    pub fn kind(&self) -> MediaKind {
        self.kind
    }
}

impl Write for CappedAtomicWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self.written.saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        if next > self.limit {
            self.exceeded.store(true, Ordering::Relaxed);
            return Err(io::Error::other("media byte cap exceeded"));
        }
        let n = self.file.write(buf)?;
        self.written = self.written.saturating_add(u64::try_from(n).unwrap_or(0));
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for CappedAtomicWriter {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = self.file.seek(pos)?;
        self.written = next;
        Ok(next)
    }
}

impl DownloadWriter for CappedAtomicWriter {
    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)?;
        self.written = len;
        Ok(())
    }
}

/// Validates parameters for a `MediaVariant::Full` WhatsApp download and builds
/// the verified `DownloadParams` + `DownloadLimits`.
pub fn prepare_full_download(
    media: &MediaRef,
    destination: &Path,
    cache_root: Option<&Path>,
) -> Result<(DownloadParams, DownloadLimits, u64), MediaError> {
    validate_cache_destination(destination, cache_root)?;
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
            "attachment has no WhatsApp source",
        )));
    };
    let cap = media.kind.max_download_bytes();
    if *file_length > cap || media.size_bytes.is_some_and(|size| size > cap) {
        return Err(MediaError::TooLarge { kind: media.kind });
    }
    if direct_path.trim().is_empty() {
        return Err(MediaError::Failed(String::from("missing WhatsApp direct path")));
    }
    let key = decode_32_bytes(media_key, "media key")?;
    let sha = decode_32_bytes(file_sha256, "file hash")?;
    let enc_sha = decode_32_bytes(file_enc_sha256, "encrypted hash")?;
    let wa_type = map_media_type(media_type)?;
    let params = DownloadParams::encrypted(
        direct_path.as_str(),
        &key,
        &sha,
        &enc_sha,
        *file_length,
        wa_type,
    )
    .map_err(|error| MediaError::Failed(error.to_string()))?;
    // Allow up to 64 bytes overhead on the encrypted wire stream for PKCS7
    // padding + 10-byte HMAC while capping decrypted plaintext strictly at `cap`.
    let limits = DownloadLimits::new(cap.saturating_add(64), cap);
    Ok((params, limits, cap))
}

type FetcherSlot = Arc<Mutex<Option<(Arc<Client>, Handle)>>>;

/// Shared handle connecting `MediaService` on the UI side with the active
/// `whatsapp_rust::Client` inside `provider_whatsapp::run`.
#[derive(Clone, Default)]
pub struct WhatsAppFetcherHandle {
    inner: FetcherSlot,
}

impl std::fmt::Debug for WhatsAppFetcherHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let connected = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        f.debug_struct("WhatsAppFetcherHandle")
            .field("connected", &connected)
            .finish()
    }
}

impl WhatsAppFetcherHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, client: Arc<Client>, runtime: Handle) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = Some((client, runtime));
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    fn current(&self) -> Option<(Arc<Client>, Handle)> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl MediaFetcher for WhatsAppFetcherHandle {
    fn fetch(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        if cancelled() {
            return Err(MediaError::Failed(String::from("cancelled")));
        }
        match variant {
            MediaVariant::Thumb => Err(MediaError::Failed(String::from(
                "thumbnails are inline on WhatsApp messages",
            ))),
            MediaVariant::Avatar => {
                if media.size_bytes.is_some_and(|size| size > MAX_AVATAR_BYTES) {
                    return Err(MediaError::TooLarge { kind: media.kind });
                }
                fetch_avatar_url(media, destination, progress, cancelled)
            }
            MediaVariant::Full => {
                let (params, limits, cap) = prepare_full_download(media, destination, None)?;
                let Some((client, rt)) = self.current() else {
                    return Err(MediaError::Failed(String::from(
                        "WhatsApp client is not connected",
                    )));
                };
                download_full_with_client(&client, &rt, media, params, limits, cap, destination, progress, cancelled)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn download_full_with_client(
    client: &Arc<Client>,
    rt: &Handle,
    media: &MediaRef,
    params: DownloadParams,
    limits: DownloadLimits,
    cap: u64,
    destination: &Path,
    progress: &mut dyn FnMut(u64, u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<u64, MediaError> {
    let tmp = atomic_temp_path(destination);
    let exceeded = Arc::new(AtomicBool::new(false));
    let writer = CappedAtomicWriter::create(&tmp, cap, media.kind, Arc::clone(&exceeded))?;

    let client = Arc::clone(client);
    let mut task = rt.spawn(async move { client.download_to_writer(&params, writer, limits).await });

    let result = rt.block_on(async {
        loop {
            if cancelled() {
                task.abort();
                return Err(MediaError::Failed(String::from("cancelled")));
            }
            tokio::select! {
                joined = &mut task => {
                    return match joined {
                        Ok(Ok(writer)) => Ok(writer),
                        Ok(Err(error)) => Err(MediaError::Failed(error.to_string())),
                        Err(join_error) => Err(MediaError::Failed(join_error.to_string())),
                    };
                }
                () = tokio::time::sleep(DOWNLOAD_CANCEL_POLL) => {}
            }
        }
    });

    let written_writer = match result {
        Ok(writer) => writer,
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            if exceeded.load(Ordering::Relaxed) {
                return Err(MediaError::TooLarge { kind: media.kind });
            }
            return Err(error);
        }
    };

    if exceeded.load(Ordering::Relaxed) || written_writer.written() > cap {
        drop(written_writer);
        let _ = std::fs::remove_file(&tmp);
        return Err(MediaError::TooLarge { kind: media.kind });
    }
    let file = written_writer.into_inner();
    if let Err(error) = file.sync_all() {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(MediaError::Io(error.to_string()));
    }
    drop(file);

    let final_len = std::fs::metadata(&tmp)
        .map(|meta| meta.len())
        .map_err(|error| {
            let _ = std::fs::remove_file(&tmp);
            MediaError::Io(error.to_string())
        })?;
    if final_len > cap {
        let _ = std::fs::remove_file(&tmp);
        return Err(MediaError::TooLarge { kind: media.kind });
    }
    let _ = std::fs::remove_file(destination);
    if let Err(error) = std::fs::rename(&tmp, destination) {
        let _ = std::fs::remove_file(&tmp);
        return Err(MediaError::Io(error.to_string()));
    }
    let total = media.size_bytes.unwrap_or(final_len).max(final_len);
    progress(final_len, total);
    Ok(final_len)
}

fn non_empty_bytes(bytes: Option<&[u8]>) -> Option<Vec<u8>> {
    bytes.filter(|slice| !slice.is_empty()).map(ToOwned::to_owned)
}

fn build_wa_source(
    media_type: &str,
    direct_path: Option<&str>,
    media_key: Option<&[u8]>,
    file_enc_sha256: Option<&[u8]>,
    file_sha256: Option<&[u8]>,
    file_length: Option<u64>,
) -> MediaSource {
    MediaSource::WhatsApp {
        direct_path: direct_path.unwrap_or_default().to_owned(),
        media_key: BASE64.encode(media_key.unwrap_or(&[])),
        file_enc_sha256: BASE64.encode(file_enc_sha256.unwrap_or(&[])),
        file_sha256: BASE64.encode(file_sha256.unwrap_or(&[])),
        file_length: file_length.unwrap_or(0),
        media_type: media_type.to_owned(),
    }
}

/// Extracts [`MediaRef`] (including embedded thumbnails and WhatsApp CDN
/// decryption metadata) for images, videos, audio, voice notes, stickers, and
/// documents. Mirrors `sidecar-go`'s `mediaOf`.
pub fn extract_media_ref(message: &wa::Message, room_id: &str, message_id: &str) -> Option<MediaRef> {
    let base = message.get_base_message();
    let room_id = RoomId::new(room_id.to_owned());
    let message_id = MessageId::new(message_id.to_owned());

    if let Some(img) = base.image_message.as_option() {
        return Some(MediaRef {
            platform: Platform::WhatsApp,
            room_id,
            message_id,
            kind: MediaKind::Image,
            mime: img.mimetype.clone().filter(|s| !s.is_empty()),
            size_bytes: img.file_length,
            width: img.width,
            height: img.height,
            duration_ms: None,
            file_name: None,
            thumbnail: non_empty_bytes(img.jpeg_thumbnail.as_deref()),
            source: build_wa_source(
                "image",
                img.direct_path.as_deref(),
                img.media_key.as_deref(),
                img.file_enc_sha256.as_deref(),
                img.file_sha256.as_deref(),
                img.file_length,
            ),
        });
    }
    if let Some(vid) = base.video_message.as_option() {
        return Some(MediaRef {
            platform: Platform::WhatsApp,
            room_id,
            message_id,
            kind: MediaKind::Video,
            mime: vid.mimetype.clone().filter(|s| !s.is_empty()),
            size_bytes: vid.file_length,
            width: vid.width,
            height: vid.height,
            duration_ms: vid.seconds.map(|s| u64::from(s).saturating_mul(1000)),
            file_name: None,
            thumbnail: non_empty_bytes(vid.jpeg_thumbnail.as_deref()),
            source: build_wa_source(
                "video",
                vid.direct_path.as_deref(),
                vid.media_key.as_deref(),
                vid.file_enc_sha256.as_deref(),
                vid.file_sha256.as_deref(),
                vid.file_length,
            ),
        });
    }
    if let Some(aud) = base.audio_message.as_option() {
        let is_voice = aud.ptt.unwrap_or(false);
        return Some(MediaRef {
            platform: Platform::WhatsApp,
            room_id,
            message_id,
            kind: if is_voice {
                MediaKind::Voice
            } else {
                MediaKind::Audio
            },
            mime: aud.mimetype.clone().filter(|s| !s.is_empty()),
            size_bytes: aud.file_length,
            width: None,
            height: None,
            duration_ms: aud.seconds.map(|s| u64::from(s).saturating_mul(1000)),
            file_name: None,
            thumbnail: None,
            source: build_wa_source(
                if is_voice { "voice" } else { "audio" },
                aud.direct_path.as_deref(),
                aud.media_key.as_deref(),
                aud.file_enc_sha256.as_deref(),
                aud.file_sha256.as_deref(),
                aud.file_length,
            ),
        });
    }
    if let Some(sticker) = base.sticker_message.as_option() {
        return Some(MediaRef {
            platform: Platform::WhatsApp,
            room_id,
            message_id,
            kind: MediaKind::Sticker,
            mime: sticker.mimetype.clone().filter(|s| !s.is_empty()),
            size_bytes: sticker.file_length,
            width: sticker.width,
            height: sticker.height,
            duration_ms: None,
            file_name: None,
            thumbnail: non_empty_bytes(sticker.png_thumbnail.as_deref()),
            source: build_wa_source(
                "sticker",
                sticker.direct_path.as_deref(),
                sticker.media_key.as_deref(),
                sticker.file_enc_sha256.as_deref(),
                sticker.file_sha256.as_deref(),
                sticker.file_length,
            ),
        });
    }
    if let Some(doc) = base.document_message.as_option() {
        return Some(MediaRef {
            platform: Platform::WhatsApp,
            room_id,
            message_id,
            kind: MediaKind::File,
            mime: doc.mimetype.clone().filter(|s| !s.is_empty()),
            size_bytes: doc.file_length,
            width: None,
            height: None,
            duration_ms: None,
            file_name: doc.file_name.clone().filter(|s| !s.is_empty()),
            thumbnail: non_empty_bytes(doc.jpeg_thumbnail.as_deref()),
            source: build_wa_source(
                "document",
                doc.direct_path.as_deref(),
                doc.media_key.as_deref(),
                doc.file_enc_sha256.as_deref(),
                doc.file_sha256.as_deref(),
                doc.file_length,
            ),
        });
    }
    None
}

/// Uploads and sends a document file via WhatsApp CDN, returning either a
/// `SendAck` event or `MessageStatusUpdated(Failed)` against `req_id`.
pub async fn send_file_with_client(
    client: &Client,
    room: &RoomId,
    path: &Path,
    req_id: &MessageId,
    now_ms: i64,
) -> ProviderEvent {
    let failed = || ProviderEvent::MessageStatusUpdated {
        platform: Platform::WhatsApp,
        room_id: room.clone(),
        message_id: req_id.clone(),
        status: MessageStatus::Failed,
    };
    let Ok(jid) = room.as_str().parse::<Jid>() else {
        return failed();
    };
    let max_bytes = MediaKind::File.max_download_bytes();
    let Ok(meta) = std::fs::metadata(path) else {
        return failed();
    };
    if !meta.is_file() || meta.len() > max_bytes {
        return failed();
    }
    let Ok(data) = std::fs::read(path) else {
        return failed();
    };
    let size = u64::try_from(data.len()).unwrap_or(0);
    let Ok(upload) = client
        .upload(data, MediaType::Document, UploadOptions::new())
        .await
    else {
        return failed();
    };
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("attachment")
        .to_owned();
    let mut doc = wa::message::DocumentMessage::default();
    doc.title = Some(name.clone());
    doc.file_name = Some(name.clone());
    doc.mimetype = Some(String::from("application/octet-stream"));
    doc.file_length = Some(size);
    doc.url = Some(upload.url);
    doc.direct_path = Some(upload.direct_path);
    doc.media_key = Some(upload.media_key.to_vec());
    doc.file_enc_sha256 = Some(upload.file_enc_sha256.to_vec());
    doc.file_sha256 = Some(upload.file_sha256.to_vec());
    let mut msg = wa::Message::default();
    msg.document_message = whatsapp_rust::protobuf::MessageField::some(doc);

    match client.send_message(jid, msg).await {
        Ok(result) => {
            let mut message = UnifiedMessage::new(
                Platform::WhatsApp,
                room.clone(),
                MessageId::new(result.message_id.as_str()),
                now_ms,
                true,
                MessageContent::File {
                    name,
                    size,
                    path: Some(path.display().to_string()),
                },
            );
            message.advance_status(MessageStatus::Sent);
            ProviderEvent::SendAck {
                platform: Platform::WhatsApp,
                room_id: room.clone(),
                req_id: req_id.clone(),
                otid: None,
                message,
            }
        }
        Err(_) => failed(),
    }
}
