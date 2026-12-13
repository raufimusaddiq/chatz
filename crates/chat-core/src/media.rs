//! Media backend: metadata (`MediaRef`), a bounded download service, an
//! LRU-capped disk cache, and safe platform open/reveal helpers.
//!
//! Nothing here touches `MessageContent` or `AppState`: a `MediaRef` is a
//! separate value keyed by `(platform, message_id)` and the providers attach it
//! with `ProviderEvent::MediaUpserted`. The UI (T-31) consumes the metadata and
//! the [`MediaService`] event stream.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::model::{MessageId, Platform, RoomId};

/// Cap for a single image download. Anything larger fails cleanly; Rune's
/// decoder (T-31) never receives an unbounded buffer.
pub const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
/// One avatar photo: small by construction (the list shows 24-56 pt), so the
/// `avatar` variant caps far below the image cap.
pub const MAX_AVATAR_BYTES: u64 = 512 * 1024;
pub const MAX_STICKER_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_VIDEO_BYTES: u64 = 500 * 1024 * 1024;
pub const MAX_VOICE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_AUDIO_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;

/// Kind of a media attachment. Mirrors `MediaKind` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Sticker,
    Video,
    Voice,
    Audio,
    File,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Sticker => "sticker",
            Self::Video => "video",
            Self::Voice => "voice",
            Self::Audio => "audio",
            Self::File => "file",
        }
    }

    /// The backend's hard cap for one download of this kind.
    pub fn max_download_bytes(self) -> u64 {
        match self {
            Self::Image => MAX_IMAGE_BYTES,
            Self::Sticker => MAX_STICKER_BYTES,
            Self::Video => MAX_VIDEO_BYTES,
            Self::Voice => MAX_VOICE_BYTES,
            Self::Audio => MAX_AUDIO_BYTES,
            Self::File => MAX_FILE_BYTES,
        }
    }
}

/// Which cached representation of a message's media this key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaVariant {
    /// The inline/stripped preview the provider already shipped.
    Thumb,
    /// The full media file, downloaded on demand.
    Full,
    /// A profile photo / channel picture (T-45). Small size cap, image MIME
    /// allowlist only; keyed with the owner's avatar version.
    Avatar,
}

impl MediaVariant {
    fn as_str(self) -> &'static str {
        match self {
            Self::Thumb => "thumb",
            Self::Full => "full",
            Self::Avatar => "avatar",
        }
    }
}

/// Cache/download identity: a media item is unique per platform message and
/// variant.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MediaKey {
    pub platform: Platform,
    pub message_id: MessageId,
    pub variant: MediaVariant,
}

impl MediaKey {
    pub fn new(platform: Platform, message_id: &MessageId, variant: MediaVariant) -> Self {
        Self {
            platform,
            message_id: message_id.clone(),
            variant,
        }
    }
}

/// Where the bytes come from. A remote filename never appears here. Slack's
/// bearer token is never stored; WhatsApp's media key/hashes are stored because
/// decryption must work after a restart, and `Debug` redacts them so they never
/// reach a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    /// A URL a provider can fetch with its own credentials.
    Url { url: String },
    /// A provider-private locator (grammers media id, ...).
    Handle { locator: String },
    /// WhatsApp's downloadable fields, captured from the message so a download
    /// does not depend on in-memory state or a live message object.
    WhatsApp {
        direct_path: String,
        /// Base64 media key. Secret: redacted by `Debug`, never logged.
        media_key: String,
        file_enc_sha256: String,
        file_sha256: String,
        file_length: u64,
        media_type: String,
    },
}

impl fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url { url } => {
                let display = if url.contains('?') {
                    "<redacted>"
                } else {
                    url.as_str()
                };
                f.debug_struct("Url").field("url", &display).finish()
            }
            Self::Handle { locator } => {
                f.debug_struct("Handle").field("locator", locator).finish()
            }
            Self::WhatsApp {
                direct_path,
                file_length,
                media_type,
                ..
            } => f
                .debug_struct("WhatsApp")
                .field("direct_path", direct_path)
                .field("file_length", file_length)
                .field("media_type", media_type)
                .field("media_key", &"<redacted>")
                .field("hashes", &"<redacted>")
                .finish(),
        }
    }
}

/// Metadata for one attachment. `thumbnail` is the inline preview bytes the
/// platform already embedded (Telegram cached/stripped, WhatsApp JPEG), if any.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRef {
    pub platform: Platform,
    pub room_id: RoomId,
    pub message_id: MessageId,
    pub kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// Inline preview bytes, base64 on the wire.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_base64")]
    pub thumbnail: Option<Vec<u8>>,
    pub source: MediaSource,
}

impl MediaRef {
    pub fn key(&self, variant: MediaVariant) -> MediaKey {
        MediaKey::new(self.platform, &self.message_id, variant)
    }

    /// Whether the advertised size is above the kind's hard cap.
    pub fn exceeds_cap(&self) -> bool {
        self.size_bytes
            .is_some_and(|size| size > self.kind.max_download_bytes())
    }
}

// Never print image bytes (they can be megabytes and are not secret, but a log
// line is no place for them).
impl fmt::Debug for MediaRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaRef")
            .field("platform", &self.platform)
            .field("room_id", &self.room_id)
            .field("message_id", &self.message_id)
            .field("kind", &self.kind)
            .field("mime", &self.mime)
            .field("size_bytes", &self.size_bytes)
            .field("file_name", &self.file_name)
            .field(
                "thumbnail_bytes",
                &self.thumbnail.as_ref().map(Vec::len).unwrap_or(0),
            )
            .field("source", &self.source)
            .finish()
    }
}

mod opt_base64 {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Vec<u8>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => serializer.serialize_str(&STANDARD.encode(bytes)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        let encoded = Option::<String>::deserialize(deserializer)?;
        match encoded {
            Some(text) => STANDARD
                .decode(text)
                .map(Some)
                .map_err(serde::de::Error::custom),
            None => Ok(None),
        }
    }
}

/// Failures in the media backend.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("media is above the {kind:?} size cap")]
    TooLarge { kind: MediaKind },
    #[error("avatar source is not an image: {0}")]
    NotImage(String),
    #[error("no downloader is registered for {0:?}")]
    NoFetcher(Platform),
    #[error("media queue is full")]
    QueueFull,
    #[error("cache is full and every remaining entry is pinned or downloading")]
    CacheFull,
    #[error("media path escapes the cache directory")]
    EscapedCache,
    #[error("refusing to open executable/script type: {0}")]
    RefusedType(String),
    #[error("cannot launch the file manager: {0}")]
    Launch(String),
    #[error("media io: {0}")]
    Io(String),
    #[error("media state lock is poisoned")]
    Poisoned,
    #[error("download failed: {0}")]
    Failed(String),
}

/// Download state machine. One-to-one with `media_next` in `spec/LAWS.bend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    NotDownloaded,
    Downloading,
    Ready,
    Failed,
}

/// Inputs to [`transition_download`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadEvent {
    Request,
    Duplicate,
    Complete,
    Error,
    Cancel,
    Retry,
}

/// Total download transition. A duplicate request while `Downloading` stays
/// `Downloading` (one transfer, never two), and only `Failed + Retry` reopens
/// a transfer. Rust mirror of `media_next` in `spec/LAWS.bend`.
///
/// LAW: media_download_request_starts
/// LAW: media_download_duplicate_keeps
/// LAW: media_download_complete_ready
/// LAW: media_download_error_failed
/// LAW: media_download_cancel_resets
/// LAW: media_download_ready_terminal
/// LAW: media_download_retry_only_failed
pub fn transition_download(state: DownloadState, event: DownloadEvent) -> DownloadState {
    match state {
        DownloadState::NotDownloaded => match event {
            DownloadEvent::Request => DownloadState::Downloading,
            _ => DownloadState::NotDownloaded,
        },
        DownloadState::Downloading => match event {
            DownloadEvent::Complete => DownloadState::Ready,
            DownloadEvent::Error => DownloadState::Failed,
            DownloadEvent::Cancel => DownloadState::NotDownloaded,
            _ => DownloadState::Downloading,
        },
        DownloadState::Ready => DownloadState::Ready,
        DownloadState::Failed => match event {
            DownloadEvent::Retry => DownloadState::Downloading,
            _ => DownloadState::Failed,
        },
    }
}

/// True when a cache entry may be evicted: not pinned and not downloading.
/// Mirrors `entry_evictable` in `spec/LAWS.bend`.
///
/// LAW: media_cache_pinned_not_evicted
/// LAW: media_cache_downloading_not_evicted
pub fn cache_entry_evictable(pins: u32, downloading: bool) -> bool {
    pins == 0 && !downloading
}

/// The LRU victim among evictable entries: the smallest `last_used` wins.
/// Mirrors `lru_pick` in `spec/LAWS.bend`.
///
/// LAW: media_cache_lru_oldest
pub fn lru_victim(entries: &[(MediaKey, u64, bool)]) -> Option<MediaKey> {
    entries
        .iter()
        .filter(|(_, _, evictable)| *evictable)
        .min_by_key(|(_, last_used, _)| *last_used)
        .map(|(key, _, _)| key.clone())
}

/// `total <= cap`. Mirrors `cache_within` in `spec/LAWS.bend`.
///
/// LAW: media_cache_cap_holds
pub fn cache_fits(total: u64, cap: u64) -> bool {
    total <= cap
}

/// A cache hit is only Ready when the file is present; a missing file restarts
/// the transfer. Mirrors `cache_ready_state` in `spec/LAWS.bend`.
///
/// LAW: media_cache_ready_requires_file
/// LAW: media_cache_missing_restarts
pub fn cache_ready_state(present: bool) -> DownloadState {
    if present {
        DownloadState::Ready
    } else {
        DownloadState::Downloading
    }
}

/// Deterministic hex name for a key. The remote filename is never an input, so
/// a hostile `..\..\x.exe` can never become a path component. Mirrors the
/// `media_inside` model in `spec/LAWS.bend`.
///
/// LAW: media_path_filename_ignored
pub fn cache_file_name(key: &MediaKey) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(key.platform.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(key.message_id.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(key.variant.as_str().as_bytes());
    let mut name = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(name, "{byte:02x}");
    }
    name
}

/// Final cache name: the hash plus an allowlisted extension. An unknown type
/// stays `.bin`, which [`is_openable`] refuses (the UI can still Save as).
pub fn cache_file_name_with_extension(key: &MediaKey, extension: Option<&str>) -> String {
    let name = cache_file_name(key);
    match extension {
        Some(ext) if SAFE_OPEN_EXTENSIONS.contains(&ext) => format!("{name}.{ext}"),
        _ => format!("{name}.bin"),
    }
}

/// Extensions the UI may open. Everything else, including `.bin`, is refused.
pub const SAFE_OPEN_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "heic", "mp4", "mov", "webm", "mp3", "m4a", "ogg",
    "opus", "wav", "pdf", "txt", "docx", "xlsx", "pptx", "odt", "zip",
];

/// Safe cache extension for one attachment. MIME wins; a missing MIME falls
/// back to the kind, except for `File`, which stays `.bin` unless the MIME is
/// allowlisted. The remote filename is never consulted.
pub fn safe_extension(kind: MediaKind, mime: Option<&str>) -> Option<&'static str> {
    if let Some(ext) = mime.and_then(mime_extension) {
        return Some(ext);
    }
    match kind {
        MediaKind::Image => Some("jpg"),
        MediaKind::Sticker => Some("webp"),
        MediaKind::Video => Some("mp4"),
        MediaKind::Voice | MediaKind::Audio => Some("ogg"),
        MediaKind::File => None,
    }
}

fn is_image_mime(mime: &str) -> bool {
    mime.to_ascii_lowercase().starts_with("image/")
}

/// The image extension a sniffed header proves, or `None` when the bytes are
/// not one of the allowlisted image types.
pub fn sniff_image_extension(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpg");
    }
    if head.starts_with(&[0x89, b'P', b'N', b'G']) {
        return Some("png");
    }
    if head.starts_with(b"GIF8") {
        return Some("gif");
    }
    if head.starts_with(b"RIFF") && head.get(8..12).is_some_and(|brand| brand == b"WEBP") {
        return Some("webp");
    }
    if head.get(4..8).is_some_and(|tag| tag == b"ftyp")
        && head
            .get(8..12)
            .is_some_and(|brand| matches!(brand, b"heic" | b"heix" | b"hevx" | b"mif1" | b"msnv"))
    {
        return Some("heic");
    }
    None
}

/// The avatar check between fetch and publish: the 512 KB cap, then an image
/// MIME when the platform gave one, else the sniffed magic bytes. Returns the
/// extension the file publishes under.
fn avatar_checked(temp: &Path, size: u64, mime: Option<&str>) -> Result<Option<&'static str>, MediaError> {
    if size > MAX_AVATAR_BYTES {
        return Err(MediaError::TooLarge {
            kind: MediaKind::Image,
        });
    }
    if let Some(mime) = mime {
        return is_image_mime(mime).then_some(None).ok_or(MediaError::NotImage(
            mime.to_owned(),
        ));
    }
    let head = head_bytes(temp);
    sniff_image_extension(&head)
        .map(Some)
        .ok_or_else(|| MediaError::NotImage(String::from("<sniffed>")))
}

/// The first bytes of a downloaded file, for the avatar sniff.
fn head_bytes(path: &Path) -> Vec<u8> {
    use std::io::Read as _;
    let mut head = Vec::with_capacity(16);
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(16).read_to_end(&mut head);
    }
    head
}

fn mime_extension(mime: &str) -> Option<&'static str> {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/heic" | "image/heif" => Some("heic"),
        "video/mp4" => Some("mp4"),
        "video/quicktime" => Some("mov"),
        "video/webm" => Some("webm"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/ogg" | "audio/vorbis" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "application/pdf" => Some("pdf"),
        "text/plain" => Some("txt"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            Some("pptx")
        }
        "application/vnd.oasis.opendocument.text" => Some("odt"),
        "application/zip" | "application/x-zip-compressed" => Some("zip"),
        _ => None,
    }
}

/// Whether `candidate` is inside `root`. Both should already be canonical.
/// The naive model (remote name contributes segments) is refused, which is why
/// the check exists.
/// Mirrors `media_inside` in `spec/LAWS.bend`.
///
/// LAW: media_path_inside_root
/// LAW: media_path_naive_would_escape
pub fn path_is_contained(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheEntry {
    size_bytes: u64,
    last_used: u64,
    pins: u32,
    file_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexRecord {
    key: MediaKey,
    file_name: String,
    size_bytes: u64,
    last_used: u64,
}

const INDEX_FILE: &str = "index.json";

/// LRU disk cache rooted in the app data dir. The index is persisted so a
/// restart keeps sizes and mtime-based LRU order; only stale `.tmp`/`.part`
/// leftovers are removed on startup.
#[derive(Debug)]
pub struct DiskCache {
    root: PathBuf,
    index_path: PathBuf,
    cap_bytes: u64,
    used_bytes: u64,
    clock: u64,
    entries: BTreeMap<MediaKey, CacheEntry>,
    active: BTreeSet<MediaKey>,
}

impl DiskCache {
    /// Creates (or opens) the cache directory, restores the on-disk index,
    /// deletes stale temp files, then enforces the cap.
    pub fn new(root: PathBuf, cap_bytes: u64) -> Result<Self, MediaError> {
        std::fs::create_dir_all(&root).map_err(|error| MediaError::Io(error.to_string()))?;
        let root = std::fs::canonicalize(&root).map_err(|error| MediaError::Io(error.to_string()))?;
        let index_path = root.join(INDEX_FILE);
        let mut cache = Self {
            root,
            index_path,
            cap_bytes,
            used_bytes: 0,
            clock: 0,
            entries: BTreeMap::new(),
            active: BTreeSet::new(),
        };
        cache.load_index()?;
        cache.remove_stale_tmp();
        cache.enforce_cap();
        cache.save_index()?;
        Ok(cache)
    }

    fn load_index(&mut self) -> Result<(), MediaError> {
        let Ok(raw) = std::fs::read_to_string(&self.index_path) else {
            return Ok(());
        };
        let Ok(records) = serde_json::from_str::<Vec<IndexRecord>>(&raw) else {
            return Ok(());
        };
        for record in records {
            if record.file_name.contains(['/', '\\']) || record.file_name == INDEX_FILE {
                continue;
            }
            let path = self.root.join(&record.file_name);
            if !path_is_contained(&self.root, &path) {
                continue;
            }
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let size = metadata.len();
            let last_used = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(record.last_used.max(1));
            self.clock = self.clock.max(last_used);
            self.used_bytes = self.used_bytes.saturating_add(size);
            self.entries.insert(
                record.key,
                CacheEntry {
                    size_bytes: size,
                    last_used,
                    pins: 0,
                    file_name: record.file_name,
                },
            );
        }
        Ok(())
    }

    fn remove_stale_tmp(&self) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_temp = matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("tmp" | "part")
            );
            if is_temp {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn save_index(&self) -> Result<(), MediaError> {
        let records: Vec<IndexRecord> = self
            .entries
            .iter()
            .map(|(key, entry)| IndexRecord {
                key: key.clone(),
                file_name: entry.file_name.clone(),
                size_bytes: entry.size_bytes,
                last_used: entry.last_used,
            })
            .collect();
        let body =
            serde_json::to_vec(&records).map_err(|error| MediaError::Io(error.to_string()))?;
        // `.json.tmp` has the `tmp` extension so a crash cannot leave a
        // half-written index in place.
        let temp = self.root.join(format!("{INDEX_FILE}.tmp"));
        std::fs::write(&temp, body).map_err(|error| MediaError::Io(error.to_string()))?;
        std::fs::rename(&temp, &self.index_path)
            .map_err(|error| MediaError::Io(error.to_string()))
    }

    fn candidates(&self) -> Vec<(MediaKey, u64, bool)> {
        self.entries
            .iter()
            .map(|(entry_key, entry)| {
                (
                    entry_key.clone(),
                    entry.last_used,
                    cache_entry_evictable(entry.pins, self.active.contains(entry_key)),
                )
            })
            .collect()
    }

    /// Evicts LRU entries until the cap holds or nothing is evictable. Callers
    /// that inserted an entry must check the invariant themselves afterwards.
    fn enforce_cap(&mut self) {
        while !cache_fits(self.used_bytes, self.cap_bytes) {
            let Some(victim) = lru_victim(&self.candidates()) else {
                return;
            };
            self.remove_entry(&victim);
        }
    }

    fn remove_entry(&mut self, key: &MediaKey) {
        if let Some(entry) = self.entries.remove(key) {
            let path = self.root.join(&entry.file_name);
            let _ = std::fs::remove_file(path);
            self.used_bytes = self.used_bytes.saturating_sub(entry.size_bytes);
        }
        self.active.remove(key);
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    pub fn used_bytes(&self) -> u64 {
        self.used_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn checked_path(&self, name: &str) -> Result<PathBuf, MediaError> {
        if name.contains(['/', '\\']) {
            return Err(MediaError::EscapedCache);
        }
        let path = self.root.join(name);
        if !path_is_contained(&self.root, &path) {
            return Err(MediaError::EscapedCache);
        }
        Ok(path)
    }

    /// Final path for a published key. Always inside `root`.
    pub fn path_for(&self, key: &MediaKey) -> Result<PathBuf, MediaError> {
        let name = self
            .entries
            .get(key)
            .map(|entry| entry.file_name.clone())
            .unwrap_or_else(|| cache_file_name_with_extension(key, None));
        self.checked_path(&name)
    }

    /// Final path for a new publish, using the allowlisted extension.
    pub fn path_for_media(
        &self,
        key: &MediaKey,
        extension: Option<&str>,
    ) -> Result<PathBuf, MediaError> {
        self.checked_path(&cache_file_name_with_extension(key, extension))
    }

    /// Temporary `.tmp` path for an in-flight download.
    pub fn temp_path_for(&self, key: &MediaKey) -> Result<PathBuf, MediaError> {
        self.checked_path(&format!("{}.tmp", cache_file_name(key)))
    }

    pub fn begin(&mut self, key: MediaKey) {
        self.active.insert(key);
    }

    pub fn abort(&mut self, key: &MediaKey, temp: &Path) {
        let _ = std::fs::remove_file(temp);
        self.active.remove(key);
    }

    /// Atomic publish: rename `temp` over the final name, then enforce the cap.
    /// A file that cannot fit (even after evicting every evictable entry) is
    /// rolled back, so the invariant `used <= cap` always holds after Ok.
    pub fn publish(
        &mut self,
        key: MediaKey,
        temp: &Path,
        size_bytes: u64,
        extension: Option<&str>,
    ) -> Result<PathBuf, MediaError> {
        let final_path = self.path_for_media(&key, extension)?;
        if size_bytes > self.cap_bytes {
            let _ = std::fs::remove_file(temp);
            self.active.remove(&key);
            return Err(MediaError::CacheFull);
        }
        let previous = self.entries.remove(&key);
        if let Some(previous) = &previous {
            self.used_bytes = self.used_bytes.saturating_sub(previous.size_bytes);
            let old_path = self.root.join(&previous.file_name);
            if old_path != final_path {
                let _ = std::fs::remove_file(old_path);
            }
        }
        // Windows rename refuses to replace, so clear a stale file first.
        let _ = std::fs::remove_file(&final_path);
        std::fs::rename(temp, &final_path).map_err(|error| {
            self.active.remove(&key);
            MediaError::Io(error.to_string())
        })?;
        self.active.remove(&key);

        let Some(file_name) = final_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            let _ = std::fs::remove_file(&final_path);
            return Err(MediaError::EscapedCache);
        };
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(
            key.clone(),
            CacheEntry {
                size_bytes,
                last_used: self.clock,
                pins: 0,
                file_name,
            },
        );
        self.used_bytes = self.used_bytes.saturating_add(size_bytes);

        self.enforce_cap();
        if !self.entries.contains_key(&key)
            || !cache_fits(self.used_bytes, self.cap_bytes)
        {
            self.remove_entry(&key);
            let _ = std::fs::remove_file(&final_path);
            let _ = self.save_index();
            return Err(MediaError::CacheFull);
        }
        self.save_index()?;
        Ok(final_path)
    }

    /// Records a read and returns the cached path. A missing/irregular file
    /// drops the index entry (and its size) so the next request re-downloads
    /// instead of reporting a false Ready.
    pub fn touch(&mut self, key: &MediaKey) -> Option<PathBuf> {
        let file_name = self.entries.get(key)?.file_name.clone();
        let path = self.root.join(&file_name);
        let present = std::fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.file_type().is_file());
        if !present {
            self.remove_entry(key);
            let _ = self.save_index();
            return None;
        }
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = clock;
        Some(path)
    }

    pub fn pin(&mut self, key: &MediaKey) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.pins = entry.pins.saturating_add(1);
        }
    }

    pub fn unpin(&mut self, key: &MediaKey) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.pins = entry.pins.saturating_sub(1);
        }
    }

    pub fn is_cached(&self, key: &MediaKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Removes every cached file (pinned or not) and reports how many went.
    pub fn clear(&mut self) -> Result<usize, MediaError> {
        let removed = self.entries.len();
        for entry in self.entries.values() {
            let path = self.root.join(&entry.file_name);
            let _ = std::fs::remove_file(path);
        }
        self.remove_stale_tmp();
        let _ = std::fs::remove_file(&self.index_path);
        self.entries.clear();
        self.active.clear();
        self.used_bytes = 0;
        Ok(removed)
    }

    /// Updates the size cap and immediately evicts LRU entries to satisfy `used <= cap`.
    pub fn set_cap_bytes(&mut self, cap_bytes: u64) -> Result<(), MediaError> {
        self.cap_bytes = cap_bytes;
        self.enforce_cap();
        self.save_index()
    }
}

impl Drop for DiskCache {
    fn drop(&mut self) {
        let _ = self.save_index();
    }
}

/// A downloader for one platform. Implementations must write the bytes to
/// `destination` (a `.part` path inside the cache) and report progress.
pub trait MediaFetcher: Send + Sync {
    fn fetch(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError>;
}

/// Events consumed by the UI. All carry the [`MediaKey`] the UI used to request.
#[derive(Debug, Clone)]
pub enum MediaEvent {
    Progress {
        key: MediaKey,
        done: u64,
        total: u64,
    },
    Ready {
        key: MediaKey,
        path: PathBuf,
    },
    Failed {
        key: MediaKey,
        reason: String,
    },
    Cancelled {
        key: MediaKey,
    },
}

#[derive(Debug)]
struct Work {
    media: MediaRef,
    variant: MediaVariant,
}

struct Shared {
    states: BTreeMap<MediaKey, DownloadState>,
    cancelled: BTreeSet<MediaKey>,
    cache: DiskCache,
    fetchers: BTreeMap<Platform, Arc<dyn MediaFetcher>>,
}

/// Bounded media download service: one 256-deep queue per worker, a fixed
/// worker pool, dedup by key, cancel by key, and progress/ready/failed events.
pub struct MediaService {
    senders: Vec<mpsc::Sender<Work>>,
    events: mpsc::Receiver<MediaEvent>,
    event_tx: mpsc::Sender<MediaEvent>,
    shared: Arc<Mutex<Shared>>,
    handles: Vec<JoinHandle<()>>,
    round_robin: AtomicUsize,
}

impl fmt::Debug for MediaService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaService")
            .field("workers", &self.senders.len())
            .finish()
    }
}

impl MediaService {
    /// Spawns `workers` (at least one) threads. Each owns a bounded
    /// `mpsc::channel(256)`; `request` round-robins across them.
    pub fn spawn(
        cache: DiskCache,
        fetchers: BTreeMap<Platform, Arc<dyn MediaFetcher>>,
        workers: usize,
    ) -> Result<Self, MediaError> {
        let workers = workers.max(1);
        let (event_tx, event_rx) = mpsc::channel(256);
        let shared = Arc::new(Mutex::new(Shared {
            states: BTreeMap::new(),
            cancelled: BTreeSet::new(),
            cache,
            fetchers,
        }));
        let mut senders = Vec::with_capacity(workers);
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (work_tx, work_rx) = mpsc::channel(256);
            senders.push(work_tx);
            let shared = Arc::clone(&shared);
            let event_tx = event_tx.clone();
            let handle = std::thread::Builder::new()
                .name(String::from("chatmux-media"))
                .spawn(move || worker_loop(work_rx, shared, event_tx))
                .map_err(|error| MediaError::Io(error.to_string()))?;
            handles.push(handle);
        }
        Ok(Self {
            senders,
            events: event_rx,
            event_tx,
            shared,
            handles,
            round_robin: AtomicUsize::new(0),
        })
    }

    /// Requests `Full` (or `Thumb`) bytes. A request while the key is already
    /// downloading or ready is a no-op, so two callers share one transfer.
    pub fn request(&self, media: &MediaRef, variant: MediaVariant) -> Result<MediaKey, MediaError> {
        self.enqueue(media, variant, false)
    }

    /// Reopens a failed download. Any other state is unchanged by the L1-style
    /// `transition_download`.
    pub fn retry(&self, media: &MediaRef, variant: MediaVariant) -> Result<MediaKey, MediaError> {
        self.enqueue(media, variant, true)
    }

    /// Downloads only when the per-platform/global auto-download policy allows
    /// it. Returns `None` when the policy says no (nothing is queued).
    pub fn auto_request(
        &self,
        media: &MediaRef,
        settings: &MediaSettings,
    ) -> Result<Option<MediaKey>, MediaError> {
        if auto_download_allowed(media.kind, media.platform, settings) {
            self.request(media, MediaVariant::Full).map(Some)
        } else {
            Ok(None)
        }
    }

    fn enqueue(
        &self,
        media: &MediaRef,
        variant: MediaVariant,
        retry: bool,
    ) -> Result<MediaKey, MediaError> {
        let key = media.key(variant);
        let cap = match variant {
            MediaVariant::Avatar => MAX_AVATAR_BYTES,
            _ => media.kind.max_download_bytes(),
        };
        if media.size_bytes.is_some_and(|size| size > cap) {
            self.set_failed(&key);
            return Err(MediaError::TooLarge { kind: media.kind });
        }
        // Avatars are photos only: a source that resolves to anything else is
        // refused instead of cached.
        if variant == MediaVariant::Avatar
            && media
                .mime
                .as_deref()
                .is_some_and(|mime| !is_image_mime(mime))
        {
            let mime = media.mime.clone().unwrap_or_default();
            self.set_failed(&key);
            return Err(MediaError::NotImage(mime));
        }
        {
            let mut shared = self.shared.lock().map_err(|_| MediaError::Poisoned)?;
            let hit = shared.cache.touch(&key);
            match (cache_ready_state(hit.is_some()), hit) {
                (DownloadState::Ready, Some(path)) => {
                    shared.states.insert(key.clone(), DownloadState::Ready);
                    let _ = self.event_tx.try_send(MediaEvent::Ready {
                        key: key.clone(),
                        path,
                    });
                    return Ok(key);
                }
                _ => {
                    // Cached-but-missing: the index entry was dropped. Reset a
                    // stale Ready so the normal Downloading/queue path runs.
                    if shared.states.get(&key).copied() == Some(DownloadState::Ready) {
                        shared
                            .states
                            .insert(key.clone(), DownloadState::NotDownloaded);
                    }
                }
            }
            let previous = shared
                .states
                .get(&key)
                .copied()
                .unwrap_or(DownloadState::NotDownloaded);
            let event = if retry {
                DownloadEvent::Retry
            } else {
                DownloadEvent::Request
            };
            let next = transition_download(previous, event);
            if next != DownloadState::Downloading || previous == DownloadState::Downloading {
                // Ready, already Downloading, or Failed without Retry: dedup.
                return Ok(key);
            }
            shared.states.insert(key.clone(), DownloadState::Downloading);
            shared.cancelled.remove(&key);
        }
        let work = Work {
            media: media.clone(),
            variant,
        };
        if !self.dispatch(work) {
            if let Ok(mut shared) = self.shared.lock() {
                shared
                    .states
                    .insert(key.clone(), DownloadState::NotDownloaded);
            }
            return Err(MediaError::QueueFull);
        }
        Ok(key)
    }

    fn dispatch(&self, work: Work) -> bool {
        let count = self.senders.len();
        if count == 0 {
            return false;
        }
        let start = self.round_robin.fetch_add(1, Ordering::Relaxed) % count;
        for offset in 0..count {
            let index = (start + offset) % count;
            let Some(sender) = self.senders.get(index) else {
                continue;
            };
            match sender.try_send(Work {
                media: work.media.clone(),
                variant: work.variant,
            }) {
                Ok(()) => return true,
                Err(mpsc::error::TrySendError::Full(_)) => continue,
                Err(mpsc::error::TrySendError::Closed(_)) => continue,
            }
        }
        false
    }

    /// Cancels an in-flight transfer by key. A ready entry is left alone.
    pub fn cancel(&self, key: &MediaKey) {
        let Ok(mut shared) = self.shared.lock() else {
            return;
        };
        let previous = shared
            .states
            .get(key)
            .copied()
            .unwrap_or(DownloadState::NotDownloaded);
        let next = transition_download(previous, DownloadEvent::Cancel);
        if next != previous {
            shared.cancelled.insert(key.clone());
            shared.states.insert(key.clone(), next);
        }
    }

    pub fn state(&self, key: &MediaKey) -> DownloadState {
        self.shared
            .lock()
            .ok()
            .and_then(|shared| shared.states.get(key).copied())
            .unwrap_or(DownloadState::NotDownloaded)
    }

    /// Cached path for a ready key, touching LRU order.
    pub fn cached_path(&self, key: &MediaKey) -> Option<PathBuf> {
        let mut shared = self.shared.lock().ok()?;
        shared.cache.touch(key)
    }

    pub fn pin(&self, key: &MediaKey) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.cache.pin(key);
        }
    }

    pub fn unpin(&self, key: &MediaKey) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.cache.unpin(key);
        }
    }

    pub fn clear_cache(&self) -> Result<usize, MediaError> {
        let mut shared = self.shared.lock().map_err(|_| MediaError::Poisoned)?;
        let removed = shared.cache.clear()?;
        shared
            .states
            .retain(|_, state| *state == DownloadState::Downloading);
        Ok(removed)
    }

    pub fn cache_used_bytes(&self) -> u64 {
        self.shared
            .lock()
            .map_or(0, |shared| shared.cache.used_bytes())
    }

    pub fn cache_cap_bytes(&self) -> u64 {
        self.shared
            .lock()
            .map_or(0, |shared| shared.cache.cap_bytes())
    }

    pub fn set_cache_cap(&self, cap_bytes: u64) -> Result<(), MediaError> {
        let mut shared = self.shared.lock().map_err(|_| MediaError::Poisoned)?;
        shared.cache.set_cap_bytes(cap_bytes)
    }

    pub fn try_recv(&mut self) -> Option<MediaEvent> {
        self.events.try_recv().ok()
    }

    pub fn events(&mut self) -> &mut mpsc::Receiver<MediaEvent> {
        &mut self.events
    }

    fn set_failed(&self, key: &MediaKey) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.states.insert(key.clone(), DownloadState::Failed);
        }
    }

    /// Stops the workers and joins them. Dropping the service also stops them
    /// (the senders close), but `shutdown` makes that deterministic.
    pub fn shutdown(mut self) {
        self.senders.clear();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    mut receiver: mpsc::Receiver<Work>,
    shared: Arc<Mutex<Shared>>,
    events: mpsc::Sender<MediaEvent>,
) {
    while let Some(work) = receiver.blocking_recv() {
        run_work(work, &shared, &events);
    }
}

fn run_work(work: Work, shared: &Arc<Mutex<Shared>>, events: &mpsc::Sender<MediaEvent>) {
    let key = work.media.key(work.variant);
    let is_cancelled = || match shared.lock() {
        Ok(shared) => shared.cancelled.contains(&key),
        Err(_) => true,
    };

    if is_cancelled() {
        finish_cancelled(&key, shared, events);
        return;
    }

    let fetcher = match shared.lock() {
        Ok(shared) => shared.fetchers.get(&work.media.platform).cloned(),
        Err(_) => None,
    };
    let Some(fetcher) = fetcher else {
        finish_failed(
            &key,
            shared,
            events,
            format!("no downloader for {:?}", work.media.platform),
        );
        return;
    };

    let prepared = match shared.lock() {
        Ok(mut shared) => match shared.cache.temp_path_for(&key) {
            Ok(temp) => {
                shared.cache.begin(key.clone());
                Ok(temp)
            }
            Err(error) => Err(error),
        },
        Err(_) => Err(MediaError::Poisoned),
    };
    let temp = match prepared {
        Ok(temp) => temp,
        Err(error) => {
            finish_failed(&key, shared, events, error.to_string());
            return;
        }
    };

    let mut progress = |done: u64, total: u64| {
        let _ = events.try_send(MediaEvent::Progress {
            key: key.clone(),
            done,
            total,
        });
    };
    let result = fetcher.fetch(
        &work.media,
        work.variant,
        &temp,
        &mut progress,
        &is_cancelled,
    );

    if is_cancelled() {
        if let Ok(mut shared) = shared.lock() {
            shared.cache.abort(&key, &temp);
        }
        finish_cancelled(&key, shared, events);
        return;
    }

    match result {
        Ok(size) => {
            // Avatars are checked before they publish: cap, MIME allowlist or
            // a magic-byte sniff. An unchecked file never reaches the cache.
            let checked = match work.variant {
                MediaVariant::Avatar => avatar_checked(&temp, size, work.media.mime.as_deref()),
                _ => Ok(None),
            };
            let checked = match checked {
                Ok(checked) => checked,
                Err(error) => {
                    if let Ok(mut shared) = shared.lock() {
                        shared.cache.abort(&key, &temp);
                    }
                    finish_failed(&key, shared, events, error.to_string());
                    return;
                }
            };
            let extension = checked.or_else(|| safe_extension(work.media.kind, work.media.mime.as_deref()));
            let published = match shared.lock() {
                Ok(mut shared) => shared
                    .cache
                    .publish(key.clone(), &temp, size, extension),
                Err(_) => Err(MediaError::Poisoned),
            };
            match published {
                Ok(path) => {
                    if let Ok(mut shared) = shared.lock() {
                        let next = transition_download(
                            DownloadState::Downloading,
                            DownloadEvent::Complete,
                        );
                        shared.states.insert(key.clone(), next);
                    }
                    let _ = events.try_send(MediaEvent::Ready { key, path });
                }
                Err(error) => {
                    if let Ok(mut shared) = shared.lock() {
                        shared.cache.abort(&key, &temp);
                    }
                    finish_failed(&key, shared, events, error.to_string());
                }
            }
        }
        Err(error) => {
            if let Ok(mut shared) = shared.lock() {
                shared.cache.abort(&key, &temp);
            }
            finish_failed(&key, shared, events, error.to_string());
        }
    }
}

fn finish_failed(
    key: &MediaKey,
    shared: &Arc<Mutex<Shared>>,
    events: &mpsc::Sender<MediaEvent>,
    reason: String,
) {
    if let Ok(mut shared) = shared.lock() {
        let next = transition_download(DownloadState::Downloading, DownloadEvent::Error);
        shared.states.insert(key.clone(), next);
    }
    let _ = events.try_send(MediaEvent::Failed {
        key: key.clone(),
        reason,
    });
}

fn finish_cancelled(
    key: &MediaKey,
    shared: &Arc<Mutex<Shared>>,
    events: &mpsc::Sender<MediaEvent>,
) {
    if let Ok(mut shared) = shared.lock() {
        let next = transition_download(DownloadState::Downloading, DownloadEvent::Cancel);
        shared.states.insert(key.clone(), next);
        shared.cancelled.remove(key);
    }
    let _ = events.try_send(MediaEvent::Cancelled { key: key.clone() });
}

/// Media-only preferences, persisted next to `settings.json`. Kept separate
/// from [`crate::settings::Settings`] so T-28's app-ui work and this backend
/// stay additive: an old settings file still loads, and this file simply
/// defaults when missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaSettings {
    /// Cache cap in MiB. Default 1 GiB; `0` disables caching.
    pub cache_limit_mb: u64,
    pub autodownload_images: bool,
    pub autodownload_video: bool,
    pub autodownload_files: bool,
    /// Per-platform override; `None` uses the global switch.
    pub autodownload_overrides: [Option<bool>; 5],
}

impl Default for MediaSettings {
    fn default() -> Self {
        Self {
            cache_limit_mb: 1024,
            autodownload_images: default_auto_download(MediaKind::Image),
            autodownload_video: default_auto_download(MediaKind::Video),
            autodownload_files: default_auto_download(MediaKind::File),
            autodownload_overrides: [None; 5],
        }
    }
}

impl MediaSettings {
    pub fn cache_limit_bytes(&self) -> u64 {
        self.cache_limit_mb.saturating_mul(1024 * 1024)
    }

    pub fn autodownload_override(&self, platform: Platform) -> Option<bool> {
        let index = match platform {
            Platform::Telegram => 0,
            Platform::WhatsApp => 1,
            Platform::Instagram => 2,
            Platform::Messenger => 3,
            Platform::Slack => 4,
        };
        self.autodownload_overrides.get(index).copied().flatten()
    }

    /// Missing file or corrupt JSON is the defaults: media settings are never
    /// a reason the app cannot start.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), MediaError> {
        let Some(parent) = path.parent() else {
            return Err(MediaError::Io(String::from("media settings path has no parent")));
        };
        std::fs::create_dir_all(parent).map_err(|error| MediaError::Io(error.to_string()))?;
        let body =
            serde_json::to_vec_pretty(self).map_err(|error| MediaError::Io(error.to_string()))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, body).map_err(|error| MediaError::Io(error.to_string()))?;
        std::fs::rename(&temp, path).map_err(|error| MediaError::Io(error.to_string()))
    }
}

/// Auto-download policy. Images are on by default; video and files are off;
/// a per-platform override wins over the global switch. Mirrors
/// `autodl_choose` in `spec/LAWS.bend`.
///
/// LAW: media_autodl_override_wins
pub fn auto_download_allowed(kind: MediaKind, platform: Platform, settings: &MediaSettings) -> bool {
    let global = match kind {
        MediaKind::Image | MediaKind::Sticker => settings.autodownload_images,
        MediaKind::Video => settings.autodownload_video,
        MediaKind::Voice | MediaKind::Audio | MediaKind::File => settings.autodownload_files,
    };
    match settings.autodownload_override(platform) {
        Some(value) => value,
        None => global,
    }
}

/// Default policy for a kind before the user changes settings. Images and
/// stickers on, everything else off. Mirrors `autodl_default` in
/// `spec/LAWS.bend`.
///
/// LAW: media_autodl_images_on
/// LAW: media_autodl_video_off
/// LAW: media_autodl_file_off
pub fn default_auto_download(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Image | MediaKind::Sticker)
}

/// Human-readable size for the UI (`1.2 MB`).
pub fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.1} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Extensions that can execute code or scripts. Reveal refuses these; the open
/// allowlist never contains them either.
const DANGEROUS_EXTENSIONS: &[&str] = &[
    "exe", "msi", "bat", "cmd", "com", "ps1", "vbs", "js", "jse", "wsf", "scr", "lnk", "sh",
    "app", "command", "jar", "appimage", "desktop", "pif", "cpl", "hta", "reg", "url", "gadget",
    "msix", "msixbundle", "dll", "sys", "scf", "inf", "ins", "isp", "msp", "mst",
];

/// Trim the trailing dots/spaces Windows ignores, so `x.exe ` and `x.exe.`
/// cannot slip past an extension check.
fn normalized_name(name: &str) -> &str {
    name.trim_end_matches(|c: char| c == '.' || c.is_whitespace())
}

fn extension_of(name: &str) -> Option<String> {
    normalized_name(name)
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
}

/// Whether any dot-separated segment of the final path component is a
/// dangerous extension. Used by reveal, which still allows `.bin`.
pub fn harmful_extension(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return true;
    };
    normalized_name(name)
        .split('.')
        .skip(1)
        .any(|segment| DANGEROUS_EXTENSIONS.contains(&segment.to_ascii_lowercase().as_str()))
}

/// Whether the UI may open this path: only an extension from the allowlist is
/// accepted. Unknown types (including the cache's `.bin` fallback) are refused;
/// the UI still offers Save as / reveal. Mirrors `open_allowed` in
/// `spec/LAWS.bend`.
///
/// LAW: media_open_allowlisted_opens
/// LAW: media_open_unknown_refused
pub fn is_openable(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    match extension_of(name) {
        Some(ext) => SAFE_OPEN_EXTENSIONS.contains(&ext.as_str()),
        None => false,
    }
}

/// Reveal is non-executing, so `.bin` is allowed; script/executable types are
/// still refused.
pub fn is_revealable(path: &Path) -> bool {
    !harmful_extension(path)
}

/// Opens a cached file with the user's default app. Only allowlisted types
/// reach the OS.
pub fn open_with_default_app(path: &Path) -> Result<(), MediaError> {
    if !is_openable(path) {
        return Err(MediaError::RefusedType(path.display().to_string()));
    }
    if !path.is_file() {
        return Err(MediaError::Io(format!(
            "{} does not exist",
            path.display()
        )));
    }
    let mut command = platform_open_command(path);
    command
        .spawn()
        .map(|_child| ())
        .map_err(|error| MediaError::Launch(error.to_string()))
}

/// Reveals a cached file in the platform file manager. `.bin` is revealable
/// (Save as), executable/script types are not.
pub fn reveal_in_folder(path: &Path) -> Result<(), MediaError> {
    if !is_revealable(path) {
        return Err(MediaError::RefusedType(path.display().to_string()));
    }
    let mut command = platform_reveal_command(path);
    command
        .spawn()
        .map(|_child| ())
        .map_err(|error| MediaError::Launch(error.to_string()))
}

fn platform_open_command(path: &Path) -> std::process::Command {
    #[cfg(target_os = "windows")]
    {
        let mut command = std::process::Command::new("explorer");
        command.arg(path);
        command
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = std::process::Command::new("open");
        command.arg(path);
        command
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(path);
        command
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        let mut command = std::process::Command::new("open");
        command.arg(path);
        command
    }
}

fn platform_reveal_command(path: &Path) -> std::process::Command {
    #[cfg(target_os = "windows")]
    {
        let mut command = std::process::Command::new("explorer");
        command.arg(format!("/select,{}", path.display()));
        command
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = std::process::Command::new("open");
        command.arg("-R").arg(path);
        command
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(path.parent().unwrap_or(path));
        command
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        let mut command = std::process::Command::new("open");
        command.arg(path.parent().unwrap_or(path));
        command
    }
}
