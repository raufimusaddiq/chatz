//! Runtime checks for the avatar policy (T-45): version refresh, the
//! visible-only budgeted queue, face fallback, the `avatar` media variant's cap
//! and MIME allowlist, and signed-URL redaction. No network, no unit-test
//! framework.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use chat_core::{
    AvatarFace, AvatarOwner, AvatarQueue, AvatarRef, DownloadState, MediaError, MediaFetcher,
    MediaRef, MediaService, MediaVariant, Platform, RoomId, avatar_budget, avatar_face,
    avatar_needs_fetch, sniff_image_extension,
};

type BoxError = Box<dyn Error>;

fn check(condition: bool, message: &str) -> Result<(), BoxError> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

struct FakeFetcher;

impl MediaFetcher for FakeFetcher {
    fn fetch(
        &self,
        _media: &MediaRef,
        _variant: MediaVariant,
        destination: &Path,
        progress: &mut dyn FnMut(u64, u64),
        _cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, MediaError> {
        std::fs::write(destination, b"jpeg-bytes").map_err(|error| MediaError::Io(error.to_string()))?;
        progress(9, 9);
        Ok(10)
    }
}

fn owner(platform: Platform, id: &str, version: &str) -> AvatarOwner {
    AvatarOwner {
        platform,
        room: RoomId::new(id),
        version: String::from(version),
    }
}

fn main() -> Result<(), BoxError> {
    // avatar_version_refresh: uncached fetches, same version never refetches.
    check(avatar_needs_fetch(None, "v"), "uncached owner fetches")?;
    check(!avatar_needs_fetch(Some("v"), "v"), "same version refetches")?;
    check(avatar_needs_fetch(Some("a"), "b"), "changed version fetches")?;

    // avatar_fetch_visible_only: the tick never exceeds the budget or the
    // visible set.
    check(avatar_budget(3, 2) == 2, "budget caps the visible set")?;
    check(avatar_budget(9, 2) == 2, "budget caps a large set")?;
    check(avatar_budget(1, 2) == 1, "budget never exceeds the visible set")?;

    // avatar_fallback_initials: initials unless a good image is present.
    check(avatar_face(true, false) == AvatarFace::Image, "good image draws")?;
    check(avatar_face(false, false) == AvatarFace::Initials, "absent draws initials")?;
    check(avatar_face(true, true) == AvatarFace::Initials, "failed draws initials")?;
    check(avatar_face(false, true) == AvatarFace::Initials, "absent+failed draws initials")?;

    // The queue: bounded per tick, deduped by CONFIRMED version, failures
    // retryable with backoff, unseen owners forgotten.
    let visible: Vec<AvatarOwner> = (0..24)
        .map(|index| owner(Platform::WhatsApp, &format!("room-{index}"), "1"))
        .collect();
    let mut queue = AvatarQueue::new();
    let first = queue.tick(&visible);
    check(first.len() == 16, "one tick fetches at most the budget")?;
    for fetched in &first {
        queue.confirm(fetched);
    }
    let second = queue.tick(&visible);
    check(second.len() == 8, "the budget drains over ticks")?;
    for fetched in &second {
        queue.confirm(fetched);
    }
    check(queue.tick(&visible).is_empty(), "confirmed versions never refetch")?;
    let refreshed = queue.tick(&[owner(Platform::WhatsApp, "room-3", "2")]);
    check(
        refreshed.len() == 1
            && refreshed
                .first()
                .is_some_and(|owner| owner.version == "2"),
        "a new version replaces the cached one",
    )?;
    check(
        queue.known_version(Platform::WhatsApp, &RoomId::new("room-3")) == Some("1"),
        "only a confirmed fetch marks the version known",
    )?;
    let doomed = owner(Platform::WhatsApp, "room-90", "1");
    queue.mark_failed(&doomed);
    check(
        queue.tick(std::slice::from_ref(&doomed)).is_empty(),
        "a failed owner waits for its backoff",
    )?;
    for _ in 0..64 {
        queue.tick(std::slice::from_ref(&doomed));
    }
    check(
        queue.tick(std::slice::from_ref(&doomed)).len() == 1,
        "a failed owner retries after the backoff",
    )?;
    for _ in 0..64 {
        queue.tick(&[]);
    }
    check(
        queue.known_version(Platform::WhatsApp, &RoomId::new("room-0")).is_none(),
        "unseen owners leave the known set",
    )?;

    // Magic-byte sniffing backs the allowlist when a platform gives no MIME.
    check(sniff_image_extension(&[0xff, 0xd8, 0xff, 0xe0]) == Some("jpg"), "jpeg sniffs")?;
    check(sniff_image_extension(&[0x89, b'P', b'N', b'G', 0x0d]) == Some("png"), "png sniffs")?;
    check(sniff_image_extension(b"GIF89a....") == Some("gif"), "gif sniffs")?;
    check(sniff_image_extension(b"RIFF\0\0\0\0WEBP") == Some("webp"), "webp sniffs")?;
    check(sniff_image_extension(b"\0\0\0\x0cftypheic") == Some("heic"), "heic sniffs")?;
    check(sniff_image_extension(b"junkjunk").is_none(), "non-image sniffs to none")?;

    // Signed URLs never reach a log; plain ones do.
    let signed = AvatarRef {
        platform: Platform::WhatsApp,
        owner: RoomId::new("room-1"),
        version: String::from("7"),
        url: Some(String::from("https://cdn.example/a.jpg?token=secret")),
    };
    check(
        format!("{signed:?}").contains("<redacted>"),
        "signed URL is redacted in Debug",
    )?;
    let plain = AvatarRef {
        url: Some(String::from("https://cdn.example/a.jpg")),
        ..signed.clone()
    };
    check(
        format!("{plain:?}").contains("https://cdn.example/a.jpg"),
        "plain URL is kept in Debug",
    )?;
    let media = signed.media_ref();
    check(
        media.message_id.as_str().contains(":7"),
        "the cache key carries the version",
    )?;

    // The avatar variant: 512 KB cap, image MIME allowlist, then a download.
    let dir = std::env::temp_dir().join(format!("chatmux-avatar-{}", std::process::id()));
    let cache = chat_core::DiskCache::new(dir.clone(), 4 * 1024 * 1024)?;
    let mut fetchers: BTreeMap<Platform, Arc<dyn MediaFetcher>> = BTreeMap::new();
    fetchers.insert(Platform::WhatsApp, Arc::new(FakeFetcher));
    let service = MediaService::spawn(cache, fetchers, 1)?;

    let mut huge = signed.media_ref();
    huge.size_bytes = Some(600 * 1024);
    check(
        matches!(
            service.request(&huge, MediaVariant::Avatar),
            Err(MediaError::TooLarge { .. })
        ),
        "avatar downloads are capped at 512 KB",
    )?;

    let mut not_image = signed.media_ref();
    not_image.mime = Some(String::from("application/pdf"));
    check(
        matches!(
            service.request(&not_image, MediaVariant::Avatar),
            Err(MediaError::NotImage(_))
        ),
        "non-image avatar MIME is refused",
    )?;

    let mut photo = signed.media_ref();
    photo.mime = Some(String::from("image/jpeg"));
    photo.size_bytes = Some(2048);
    let key = service.request(&photo, MediaVariant::Avatar)?;
    check(
        service.state(&key) != DownloadState::NotDownloaded,
        "a valid avatar request downloads",
    )?;
    service.shutdown();
    let _ = std::fs::remove_dir_all(&dir);

    // T-47: stable URL-path versioning + MediaSource Debug redaction.
    let v1 = chat_core::url_path_version("https://lookaside.fbsbx.com/pic/123.jpg?oh=tok1&oe=1");
    let v2 = chat_core::url_path_version("https://lookaside.fbsbx.com/pic/123.jpg?oh=tok2&oe=2");
    let v3 = chat_core::url_path_version("https://lookaside.fbsbx.com/pic/456.jpg?oh=tok2&oe=2");
    check(v1 == v2 && v1.len() == 16, "rotating signed query tokens keep same version")?;
    check(v1 != v3, "distinct paths produce distinct versions")?;
    let secret_src = chat_core::MediaSource::Url {
        url: String::from("https://pps.whatsapp.net/p?token=SUPERSECRET"),
    };
    let dbg = format!("{secret_src:?}");
    check(
        dbg.contains("<redacted>") && !dbg.contains("SUPERSECRET"),
        "MediaSource::Url redacts query string in Debug",
    )?;

    // T-47: SQLite rooms.avatar_json + contacts table + sender_id persistence & startup restore.
    let db_dir = std::env::temp_dir().join(format!("chatmux-avatar-db-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&db_dir);
    std::fs::create_dir_all(&db_dir)?;
    let db_path = db_dir.join("test.sqlite");
    let store = chat_core::Store::open(&db_path)?;
    let writer = chat_core::StoreWriter::spawn(chat_core::open_writer(&db_path)?)?;
    let wa_room = RoomId::new("1203@g.us");
    let sender = RoomId::new("5511@s.whatsapp.net");
    let room_av = AvatarRef {
        platform: Platform::WhatsApp,
        owner: wa_room.clone(),
        version: String::from("v-group"),
        url: Some(String::from("https://pps.whatsapp.net/g.jpg?oh=s1")),
    };
    let sender_av = AvatarRef {
        platform: Platform::WhatsApp,
        owner: sender.clone(),
        version: String::from("v-sender"),
        url: Some(String::from("https://pps.whatsapp.net/u.jpg?oh=s2")),
    };
    let mut rec = chat_core::RoomRecord {
        platform: Platform::WhatsApp,
        room_id: wa_room.clone(),
        name: String::from("Group"),
        peer_kind: chat_core::PeerKind::Group,
        pinned: false,
        archived: false,
        mute_until: None,
        unread: 0,
        last_activity_ts: 100,
        last_message_id: Some(chat_core::MessageId::new("m1")),
        avatar: Some(room_av.clone()),
    };
    rec.avatar = Some(room_av.clone());
    check(writer.push(chat_core::StoreJob::Room(rec)), "writer accepts room")?;
    check(
        writer.push(chat_core::StoreJob::Contact {
            platform: Platform::WhatsApp,
            owner: sender.clone(),
            full_name: Some(String::from("Ada")),
            push_name: Some(String::from("ada")),
        }),
        "writer accepts contact",
    )?;
    check(
        writer.push(chat_core::StoreJob::Avatar {
            platform: Platform::WhatsApp,
            owner: sender.clone(),
            avatar: Some(sender_av.clone()),
        }),
        "writer accepts avatar",
    )?;
    let mut msg = chat_core::UnifiedMessage::new(
        Platform::WhatsApp,
        wa_room.clone(),
        chat_core::MessageId::new("m1"),
        100,
        false,
        chat_core::MessageContent::Text(String::from("hi")),
    );
    msg.set_sender_id(Some(sender.clone()));
    check(writer.push(chat_core::StoreJob::Message(msg)), "writer accepts message")?;
    drop(writer);

    let rooms = store.load_rooms()?;
    let contacts = store.load_contacts()?;
    let msgs = store.page_before(Platform::WhatsApp, &wa_room, None, 10)?;
    check(
        msgs.first().and_then(|m| m.sender_id()) == Some(&sender),
        "messages table restores sender_id",
    )?;
    let mut restored_app = chat_core::AppState::default();
    restored_app.reduce(chat_core::AppAction::RoomsRestored { rooms });
    restored_app.reduce(chat_core::AppAction::ContactsRestored { contacts });
    check(
        restored_app.avatar(Platform::WhatsApp, &wa_room) == Some(&room_av),
        "startup restores room avatar before connect",
    )?;
    check(
        restored_app.avatar(Platform::WhatsApp, &sender) == Some(&sender_av),
        "startup restores contact/sender avatar before connect",
    )?;
    check(
        restored_app
            .room(Platform::WhatsApp, &wa_room)
            .and_then(|r| r.messages().next())
            .and_then(|m| m.sender_id())
            == Some(&sender),
        "restored room retains message sender_id",
    )?;

    restored_app.reduce(chat_core::ProviderEvent::AvatarUpserted {
        platform: Platform::WhatsApp,
        owner: sender.clone(),
        avatar: None,
    });
    check(
        restored_app.avatar(Platform::WhatsApp, &sender).is_none(),
        "AvatarUpserted None clears avatar",
    )?;
    store.purge_platform(Platform::WhatsApp)?;
    check(store.load_contacts()?.is_empty(), "purge_platform clears contacts")?;
    drop(store);
    let _ = std::fs::remove_dir_all(&db_dir);

    println!("avatar_smoke: avatar policy OK");
    Ok(())
}