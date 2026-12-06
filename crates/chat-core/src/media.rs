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
}

impl MediaVariant {
    fn as_str(self) -> &'static str {
        match self {
            Self::Thumb => "thumb",
            Self::Full => "full",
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

/// Where the bytes come from. A remote filename never appears here; only the
/// opaque locator or URL the provider resolved. Secrets (Slack's token) are
/// never stored in a `MediaSource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    /// A URL a provider can fetch with its own credentials.
    Url { url: String },
    /// A provider-private locator (grammers media id, sidecar key, ...).
    Handle { locator: String },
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

/// Deterministic hex name for a key. The remote filename is never an input, so
/// a hostile `..\..\x.exe` can never become a path component. Mirrors
/// `path_inside`/`path_inside` in `spec/LAWS.bend`.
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
    name.push_str(".bin");
    name
}

/// Whether `candidate` is inside `root`. Both should already be canonical.
/// Mirrors `path_inside` in `spec/LAWS.bend`.
///
/// LAW: media_path_inside_root
pub fn path_is_contained(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheEntry {
    size_bytes: u64,
    last_used: u64,
    pins: u32,
}

/// LRU disk cache rooted in the app data dir.
#[derive(Debug)]
pub struct DiskCache {
    root: PathBuf,
    cap_bytes: u64,
    used_bytes: u64,
    clock: u64,
    entries: BTreeMap<MediaKey, CacheEntry>,
    active: BTreeSet<MediaKey>,
}

impl DiskCache {
    /// Creates (or opens) the cache directory and canonicalizes it, so every
    /// later containment check compares canonical paths.
    pub fn new(root: PathBuf, cap_bytes: u64) -> Result<Self, MediaError> {
        std::fs::create_dir_all(&root).map_err(|error| MediaError::Io(error.to_string()))?;
        let root = std::fs::canonicalize(&root).map_err(|error| MediaError::Io(error.to_string()))?;
        // ponytail: the LRU index is in memory, so a restart starts cold. Sweep
        // leftovers instead of leaking bytes the cap cannot account for; an
        // on-disk index is the upgrade path if warm starts matter.
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        Ok(Self {
            root,
            cap_bytes,
            used_bytes: 0,
            clock: 0,
            entries: BTreeMap::new(),
            active: BTreeSet::new(),
        })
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

    /// Final path for a published key. Always inside `root`.
    pub fn path_for(&self, key: &MediaKey) -> Result<PathBuf, MediaError> {
        let path = self.root.join(cache_file_name(key));
        if !path_is_contained(&self.root, &path) {
            return Err(MediaError::EscapedCache);
        }
        Ok(path)
    }

    /// Temporary `.part` path for an in-flight download.
    pub fn temp_path_for(&self, key: &MediaKey) -> Result<PathBuf, MediaError> {
        let path = self
            .root
            .join(format!("{}.part", cache_file_name(key)));
        if !path_is_contained(&self.root, &path) {
            return Err(MediaError::EscapedCache);
        }
        Ok(path)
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
    /// rolled back, so the invariant `used <= cap` always holds after return.
    pub fn publish(
        &mut self,
        key: MediaKey,
        temp: &Path,
        size_bytes: u64,
    ) -> Result<PathBuf, MediaError> {
        let final_path = self.path_for(&key)?;
        if size_bytes > self.cap_bytes {
            let _ = std::fs::remove_file(temp);
            self.active.remove(&key);
            return Err(MediaError::CacheFull);
        }
        // Windows rename refuses to replace, so clear a stale file first.
        let _ = std::fs::remove_file(&final_path);
        std::fs::rename(temp, &final_path).map_err(|error| {
            self.active.remove(&key);
            MediaError::Io(error.to_string())
        })?;
        self.active.remove(&key);

        if let Some(previous) = self.entries.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(previous.size_bytes);
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(
            key.clone(),
            CacheEntry {
                size_bytes,
                last_used: self.clock,
                pins: 0,
            },
        );
        self.used_bytes = self.used_bytes.saturating_add(size_bytes);

        while !cache_fits(self.used_bytes, self.cap_bytes) {
            let candidates: Vec<(MediaKey, u64, bool)> = self
                .entries
                .iter()
                .map(|(entry_key, entry)| {
                    (
                        entry_key.clone(),
                        entry.last_used,
                        cache_entry_evictable(entry.pins, self.active.contains(entry_key)),
                    )
                })
                .collect();
            let Some(victim) = lru_victim(&candidates) else {
                // Nothing evictable: roll back the new entry and fail closed.
                if let Some(rolled) = self.entries.remove(&key) {
                    self.used_bytes = self.used_bytes.saturating_sub(rolled.size_bytes);
                }
                let _ = std::fs::remove_file(&final_path);
                return Err(MediaError::CacheFull);
            };
            if victim == key {
                if let Some(rolled) = self.entries.remove(&key) {
                    self.used_bytes = self.used_bytes.saturating_sub(rolled.size_bytes);
                }
                let _ = std::fs::remove_file(&final_path);
                return Err(MediaError::CacheFull);
            }
            if let Ok(path) = self.path_for(&victim) {
                let _ = std::fs::remove_file(path);
            }
            if let Some(removed) = self.entries.remove(&victim) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.size_bytes);
            }
        }
        Ok(final_path)
    }

    /// Records a read and returns the cached path.
    pub fn touch(&mut self, key: &MediaKey) -> Option<PathBuf> {
        let entry = self.entries.get_mut(key)?;
        self.clock = self.clock.saturating_add(1);
        entry.last_used = self.clock;
        self.path_for(key).ok()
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
        let mut removed = 0_usize;
        for key in self.entries.keys() {
            if let Ok(path) = self.path_for(key)
                && std::fs::remove_file(path).is_ok()
            {
                removed = removed.saturating_add(1);
            }
        }
        for entry in std::fs::read_dir(&self.root).map_err(|error| MediaError::Io(error.to_string()))? {
            let entry = entry.map_err(|error| MediaError::Io(error.to_string()))?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("part") {
                let _ = std::fs::remove_file(path);
            }
        }
        self.entries.clear();
        self.active.clear();
        self.used_bytes = 0;
        Ok(removed)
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
        if media.exceeds_cap() {
            self.set_failed(&key);
            return Err(MediaError::TooLarge { kind: media.kind });
        }
        {
            let mut shared = self.shared.lock().map_err(|_| MediaError::Poisoned)?;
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
        shared.cache.clear()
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
            let published = match shared.lock() {
                Ok(mut shared) => shared.cache.publish(key.clone(), &temp, size),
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

/// Extensions that can execute code or scripts. An open/reveal request for one
/// of these is refused; the UI shows the returned error instead.
const DANGEROUS_EXTENSIONS: &[&str] = &[
    "exe", "msi", "bat", "cmd", "com", "ps1", "vbs", "js", "jse", "wsf", "scr", "lnk", "sh",
    "app", "command", "jar", "appimage", "desktop", "pif", "cpl", "hta", "reg", "url", "gadget",
    "msix", "msixbundle", "dll", "sys", "scf", "inf", "ins", "isp", "msp", "mst",
];

/// Whether any dot-separated segment of the final path component is a
/// dangerous extension. Checking every segment also refuses double extensions
/// such as `invoice.pdf.exe` and `report.exe.txt`.
pub fn harmful_extension(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return true;
    };
    name.split('.')
        .skip(1)
        .any(|segment| DANGEROUS_EXTENSIONS.contains(&segment.to_ascii_lowercase().as_str()))
}

/// Whether the UI may hand this path to the OS. Mirrors `open_allowed` in
/// `spec/LAWS.bend`.
///
/// LAW: media_open_refuses_scripts
/// LAW: media_open_safe_types
pub fn is_openable(path: &Path) -> bool {
    !harmful_extension(path)
}

/// Opens a cached file with the user's default app. Refuses executable and
/// script types before the OS sees them.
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

/// Reveals a cached file in the platform file manager. Same refusal rule.
pub fn reveal_in_folder(path: &Path) -> Result<(), MediaError> {
    if !is_openable(path) {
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
