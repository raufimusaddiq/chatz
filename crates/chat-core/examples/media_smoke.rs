//! Runtime checks for the media backend (T-32): cache cap/LRU/pinning, path
//! containment, dedup, cancellation, state transitions, refused executables,
//! auto-download policy and Store persistence. No network, no unit-test
//! framework.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chat_core::{
    DiskCache, DownloadEvent, DownloadState, MAX_IMAGE_BYTES, MediaEvent, MediaFetcher, MediaKey,
    MediaKind, MediaRef, MediaService, MediaSettings, MediaSource, MediaVariant, MessageContent,
    MessageId, Platform, RoomId, Store, UnifiedMessage, auto_download_allowed, cache_file_name,
    default_auto_download, format_file_size, harmful_extension, is_openable, path_is_contained,
    safe_extension, transition_download,
};

type BoxError = Box<dyn Error>;

fn check(condition: bool, message: &str) -> Result<(), BoxError> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

fn media(message_id: &str, kind: MediaKind, size: Option<u64>) -> MediaRef {
    MediaRef {
        platform: Platform::Telegram,
        room_id: RoomId::new("room-1"),
        message_id: MessageId::new(message_id),
        kind,
        mime: Some(String::from("image/jpeg")),
        size_bytes: size,
        width: Some(1280),
        height: Some(720),
        duration_ms: None,
        file_name: Some(String::from("..\\..\\x.exe")),
        thumbnail: Some(vec![0xff, 0xd8, 0xff]),
        source: MediaSource::Handle {
            locator: format!("tg:{message_id}"),
        },
    }
}

struct FakeFetcher {
    starts: Arc<AtomicUsize>,
    bytes: Vec<u8>,
}

impl MediaFetcher for FakeFetcher {
    fn fetch(
        &self,
        media: &MediaRef,
        _variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, chat_core::MediaError> {
        self.starts.fetch_add(1, Ordering::Relaxed);
        let total = self.bytes.len() as u64;
        progress(0, total);
        if media.message_id.as_str() == "slow" {
            for _ in 0..40 {
                if cancelled() {
                    return Err(chat_core::MediaError::Failed(String::from("cancelled")));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        std::fs::write(destination, &self.bytes)
            .map_err(|error| chat_core::MediaError::Io(error.to_string()))?;
        progress(total, total);
        Ok(total)
    }
}

fn publish(cache: &mut DiskCache, media: &MediaRef, size: usize) -> Result<MediaKey, BoxError> {
    let key = media.key(MediaVariant::Full);
    let temp = cache.temp_path_for(&key)?;
    std::fs::write(&temp, vec![1_u8; size])?;
    let extension = safe_extension(media.kind, media.mime.as_deref());
    cache.publish(key.clone(), &temp, size as u64, extension)?;
    Ok(key)
}

fn cache_checks(root: &Path) -> Result<(), BoxError> {
    let mut cache = DiskCache::new(root.join("cache-lru"), 250)?;
    let a = media("a", MediaKind::Image, None);
    let b = media("b", MediaKind::Image, None);
    let c = media("c", MediaKind::Image, None);
    let key_a = publish(&mut cache, &a, 100)?;
    let key_b = publish(&mut cache, &b, 100)?;
    cache.touch(&key_a);
    let key_c = publish(&mut cache, &c, 100)?;
    check(cache.used_bytes() <= 250, "cache cap is violated")?;
    check(!cache.is_cached(&key_b), "LRU victim should be the untouched key")?;
    check(
        cache.is_cached(&key_a) && cache.is_cached(&key_c),
        "recent keys must survive",
    )?;

    // Pinned entries are never evicted.
    let mut pinned = DiskCache::new(root.join("cache-pin"), 250)?;
    let p = media("pinned", MediaKind::Image, None);
    let q = media("plain", MediaKind::Image, None);
    let r = media("newer", MediaKind::Image, None);
    let key_p = publish(&mut pinned, &p, 100)?;
    pinned.pin(&key_p);
    let key_q = publish(&mut pinned, &q, 100)?;
    let _key_r = publish(&mut pinned, &r, 100)?;
    check(pinned.is_cached(&key_p), "pinned entry was evicted")?;
    check(!pinned.is_cached(&key_q), "unpinned LRU entry should be evicted")?;
    check(pinned.used_bytes() <= 250, "pinned cache exceeds cap")?;
    pinned.unpin(&key_p);

    // A hostile remote filename can never become the on-disk path.
    let hostile = media("..\\..\\x.exe", MediaKind::File, None);
    let path = cache.path_for(&hostile.key(MediaVariant::Full))?;
    check(path_is_contained(cache.root(), &path), "path escaped cache root")?;
    check(!cache_file_name(&hostile.key(MediaVariant::Full)).contains('x'), "filename leaks input")?;

    // Clear removes files.
    let removed = cache.clear()?;
    check(removed > 0, "clear should remove cached files")?;
    check(cache.used_bytes() == 0, "clear must reset used bytes")?;

    // The index survives a restart: sizes and keys come back.
    let mut persisted = DiskCache::new(root.join("cache-index"), 1024)?;
    let persisted_key = publish(&mut persisted, &media("persist", MediaKind::Image, None), 64)?;
    let before = persisted.used_bytes();
    drop(persisted);
    let reopened = DiskCache::new(root.join("cache-index"), 1024)?;
    check(reopened.is_cached(&persisted_key), "index did not restore the entry")?;
    check(reopened.used_bytes() == before, "index did not restore the size")?;
    Ok(())
}

fn service_checks(root: &Path) -> Result<(), BoxError> {
    let cache = DiskCache::new(root.join("cache-service"), 1024 * 1024)?;
    let starts = Arc::new(AtomicUsize::new(0));
    let mut fetchers: BTreeMap<Platform, Arc<dyn MediaFetcher>> = BTreeMap::new();
    fetchers.insert(
        Platform::Telegram,
        Arc::new(FakeFetcher {
            starts: starts.clone(),
            bytes: vec![7_u8; 100],
        }),
    );
    let mut service = MediaService::spawn(cache, fetchers, 2)?;

    let duplicate = media("dup", MediaKind::Image, Some(100));
    let key = service.request(&duplicate, MediaVariant::Full)?;
    let second = service.request(&duplicate, MediaVariant::Full)?;
    check(key == second, "duplicate request must map to the same key")?;

    let mut ready = false;
    for _ in 0..400 {
        while let Some(event) = service.try_recv() {
            if matches!(event, MediaEvent::Ready { .. }) {
                ready = true;
            }
        }
        if service.state(&key) == DownloadState::Ready {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    check(ready, "download never became ready")?;
    check(
        starts.load(Ordering::Relaxed) == 1,
        "two requests started more than one download",
    )?;
    check(service.cached_path(&key).is_some(), "ready file is not cached")?;
    let cached_again = service.request(&duplicate, MediaVariant::Full)?;
    check(
        service.state(&cached_again) == DownloadState::Ready,
        "a cached request must return Ready",
    )?;
    check(
        starts.load(Ordering::Relaxed) == 1,
        "a cached request started another download",
    )?;

    // A cached-but-missing file drops the index entry and re-downloads.
    let cached_path = service.cached_path(&key).ok_or("cached path is missing")?;
    std::fs::remove_file(&cached_path)?;
    let re_download = service.request(&duplicate, MediaVariant::Full)?;
    check(re_download == key, "re-download key")?;
    check(
        service.state(&key) == DownloadState::Downloading,
        "a missing cache file must restart Downloading",
    )?;
    let mut fetched_again = false;
    for _ in 0..400 {
        while service.try_recv().is_some() {}
        if service.state(&key) == DownloadState::Ready {
            fetched_again = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    check(fetched_again, "missing cache file never re-downloaded")?;
    check(
        starts.load(Ordering::Relaxed) == 2,
        "missing cache file did not start a fetch",
    )?;

    // Above the per-kind cap fails before any queueing.
    let huge = media("huge", MediaKind::Image, Some(MAX_IMAGE_BYTES + 1));
    check(
        service.request(&huge, MediaVariant::Full).is_err(),
        "oversized media was accepted",
    )?;

    // Cancellation returns to NotDownloaded.
    let slow = media("slow", MediaKind::Image, Some(10));
    let slow_key = service.request(&slow, MediaVariant::Full)?;
    std::thread::sleep(Duration::from_millis(10));
    service.cancel(&slow_key);
    let mut cancelled = false;
    for _ in 0..200 {
        if service.state(&slow_key) == DownloadState::NotDownloaded {
            cancelled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    check(cancelled, "cancelled download did not return to NotDownloaded")?;

    service.shutdown();

    // A restart restores the index, so requesting the same key is Ready and
    // starts no download.
    let restarted_cache = DiskCache::new(root.join("cache-service"), 1024 * 1024)?;
    let restarts = Arc::new(AtomicUsize::new(0));
    let mut restarted_fetchers: BTreeMap<Platform, Arc<dyn MediaFetcher>> = BTreeMap::new();
    restarted_fetchers.insert(
        Platform::Telegram,
        Arc::new(FakeFetcher {
            starts: restarts.clone(),
            bytes: vec![7_u8; 100],
        }),
    );
    let restarted = MediaService::spawn(restarted_cache, restarted_fetchers, 1)?;
    let restarted_key = restarted.request(&duplicate, MediaVariant::Full)?;
    check(
        restarted.state(&restarted_key) == DownloadState::Ready,
        "restart did not report the cached key as Ready",
    )?;
    check(
        restarts.load(Ordering::Relaxed) == 0,
        "restart downloaded a key that was already cached",
    )?;
    restarted.shutdown();
    Ok(())
}

fn store_checks() -> Result<(), BoxError> {
    let store = Store::open_in_memory()?;
    let room = RoomId::new("room-1");
    let mut message = UnifiedMessage::new(
        Platform::Telegram,
        room.clone(),
        MessageId::new("m1"),
        1,
        false,
        MessageContent::Image {
            url: String::from("https://example.invalid/1.jpg"),
        },
    );
    message.set_media(Some(media("m1", MediaKind::Image, Some(100))));
    store.upsert_message(&message)?;
    let page = store.page_before(Platform::Telegram, &room, None, 10)?;
    let loaded = page.first().ok_or("no stored message")?;
    check(loaded.media().is_some(), "media metadata was not persisted")?;
    Ok(())
}

fn policy_checks() -> Result<(), BoxError> {
    let settings = MediaSettings::default();
    check(
        auto_download_allowed(MediaKind::Image, Platform::Telegram, &settings),
        "images should auto-download by default",
    )?;
    check(
        !auto_download_allowed(MediaKind::Video, Platform::Telegram, &settings),
        "videos must not auto-download by default",
    )?;
    check(
        !auto_download_allowed(MediaKind::File, Platform::Slack, &settings),
        "files must not auto-download by default",
    )?;
    check(
        default_auto_download(MediaKind::Image) && !default_auto_download(MediaKind::Video),
        "default policy is wrong",
    )?;
    let mut overridden = settings;
    if let Some(slot) = overridden.autodownload_overrides.get_mut(0) {
        *slot = Some(true);
    }
    check(
        auto_download_allowed(MediaKind::Video, Platform::Telegram, &overridden),
        "per-platform override did not win",
    )?;
    check(
        !auto_download_allowed(MediaKind::Video, Platform::Slack, &overridden),
        "override leaked to another platform",
    )?;
    Ok(())
}

fn state_checks() -> Result<(), BoxError> {
    use DownloadEvent::{Cancel, Complete, Duplicate, Error as Failed, Request, Retry};
    use DownloadState::{Downloading, Failed as FailedState, NotDownloaded, Ready};
    check(
        transition_download(NotDownloaded, Request) == Downloading,
        "request must start",
    )?;
    check(
        transition_download(Downloading, Duplicate) == Downloading,
        "duplicate must keep downloading",
    )?;
    check(
        transition_download(Downloading, Complete) == Ready,
        "complete must be ready",
    )?;
    check(
        transition_download(Downloading, Failed) == FailedState,
        "error must fail",
    )?;
    check(
        transition_download(Downloading, Cancel) == NotDownloaded,
        "cancel must reset",
    )?;
    check(
        transition_download(Ready, Request) == Ready,
        "ready is terminal",
    )?;
    check(
        transition_download(FailedState, Retry) == Downloading
            && transition_download(FailedState, Request) == FailedState,
        "retry only from failed",
    )?;
    Ok(())
}

fn open_checks() -> Result<(), BoxError> {
    check(
        harmful_extension(Path::new("..\\..\\x.exe")) && !is_openable(Path::new("x.exe")),
        "exe must be refused",
    )?;
    check(!is_openable(Path::new("invoice.pdf.EXE")), "case-insensitive refusal")?;
    check(!is_openable(Path::new("x.exe . .")), "trailing dots/spaces refused")?;
    check(!is_openable(Path::new("x.exe.")), "trailing dot refused")?;
    check(!is_openable(Path::new("run.ps1")) && !is_openable(Path::new("a.sh")), "script refusal")?;
    check(!is_openable(Path::new("unknown.bin")), "unknown extension refused")?;
    check(is_openable(Path::new("photo.jpg")) && is_openable(Path::new("doc.pdf")), "allowlist opens")?;
    check(is_openable(Path::new("photo.jpg ")), "trailing space is trimmed")?;
    check(
        chat_core::open_with_default_app(Path::new("missing.ps1")).is_err(),
        "open must refuse scripts",
    )?;
    check(
        chat_core::is_revealable(Path::new("unknown.bin"))
            && !chat_core::is_revealable(Path::new("x.exe")),
        "reveal allows .bin but never scripts",
    )?;
    check(
        safe_extension(MediaKind::Image, Some("image/png")) == Some("png")
            && safe_extension(MediaKind::File, Some("application/x-msdownload")).is_none(),
        "MIME allowlist drives the cache extension",
    )?;
    check(
        safe_extension(MediaKind::File, None).is_none(),
        "unknown file stays .bin",
    )?;
    check(format_file_size(1_258_291) == "1.2 MB", "size format")?;
    Ok(())
}

fn main() -> Result<(), BoxError> {
    let root = std::env::temp_dir().join(format!("chatmux-media-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;

    state_checks()?;
    open_checks()?;
    policy_checks()?;
    cache_checks(&root)?;
    service_checks(&root)?;
    store_checks()?;

    let _ = std::fs::remove_dir_all(&root);
    println!("media_smoke: OK");
    Ok(())
}
