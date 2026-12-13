//! Recorded-payload checks for the sidecar media path: the additive
//! `message.media` JSON decodes into `MediaRef`, and the `download_media`
//! adapter writes through the cache `.part` path. No network, no account.

use std::error::Error;

use chat_core::{
    AvatarOwner, AvatarQueue, MediaFetcher, MediaKind, MediaRef, MediaSource, MediaVariant,
    MessageId, Platform, ProviderEvent, RoomId, SidecarCommand, url_path_version,
};
use provider_sidecar::media::{AvatarUrlFetcher, SidecarFetcher};
use tokio::sync::mpsc;

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    // WhatsApp image as the Go sidecar emits it (~/sidecar-go main.go mediaOf).
    let line = r#"{
        "type": "message_received",
        "message": {
            "platform": "whats_app",
            "room_id": "1203630@g.us",
            "id": "ABC123",
            "timestamp": 1700000000000,
            "is_from_me": false,
            "sender_name": "Alice",
            "content": {"image": {"url": "https://mmg.whatsapp.net/x"}},
            "status": "read",
            "media": {
                "platform": "whats_app",
                "room_id": "1203630@g.us",
                "message_id": "ABC123",
                "kind": "image",
                "mime": "image/jpeg",
                "size_bytes": 1234,
                "width": 800,
                "height": 600,
                "thumbnail": "/9j/2Q==",
                "source": {
                    "kind": "whats_app",
                    "direct_path": "/x/ABC123",
                    "media_key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                    "file_enc_sha256": "",
                    "file_sha256": "",
                    "file_length": 1234,
                    "media_type": "image"
                }
            }
        }
    }"#;
    let event: ProviderEvent = serde_json::from_str(line)?;
    let ProviderEvent::MessageReceived { message } = event else {
        return Err(String::from("expected message_received").into());
    };
    let media = message.media().ok_or("media metadata was dropped")?;
    check(media.kind == MediaKind::Image, "kind")?;
    check(media.mime.as_deref() == Some("image/jpeg"), "mime")?;
    check(media.size_bytes == Some(1234), "size")?;
    check(media.thumbnail.as_deref() == Some(&[0xff, 0xd8, 0xff, 0xd9][..]), "thumbnail base64")?;
    check(
        matches!(
            &media.source,
            MediaSource::WhatsApp { direct_path, .. } if direct_path == "/x/ABC123"
        ),
        "WhatsApp source fields",
    )?;

    // The adapter sends download_media and waits for the atomic write.
    let (commands, mut receiver) = mpsc::channel::<SidecarCommand>(4);
    let dest = std::env::temp_dir().join(format!("chatmux-sidecar-media-{}.part", std::process::id()));
    let dest_for_writer = dest.clone();
    let writer = std::thread::spawn(move || {
        if let Some(SidecarCommand::DownloadMedia { dest, .. }) = receiver.blocking_recv() {
            let _ = std::fs::write(dest, vec![1_u8; 32]);
        }
    });
    let fetcher = SidecarFetcher::new(commands);
    let mut progress = |_done: u64, _total: u64| {};
    let size = fetcher.fetch(media, MediaVariant::Full, &dest, &mut progress, &|| false)?;
    writer.join().map_err(|_| String::from("writer thread panicked"))?;
    check(size == 32, "fetcher must report the written size")?;
    let _ = std::fs::remove_file(&dest_for_writer);

    // T-47: sidecar avatar_upserted + privacy-hidden null + sender_id + URL redaction.
    let wa_av_line = r#"{
        "type": "avatar_upserted",
        "platform": "whats_app",
        "owner": "5511@s.whatsapp.net",
        "avatar": {
            "platform": "whats_app",
            "owner": "5511@s.whatsapp.net",
            "version": "17009911",
            "url": "https://pps.whatsapp.net/v/t61.24694-24/photo.jpg?oh=SECRET_TOK&oe=99"
        }
    }"#;
    let ProviderEvent::AvatarUpserted {
        platform,
        owner,
        avatar: Some(wa_av),
    } = serde_json::from_str::<ProviderEvent>(wa_av_line)?
    else {
        return Err(String::from("expected WhatsApp avatar_upserted").into());
    };
    check(
        platform == Platform::WhatsApp && owner == RoomId::new("5511@s.whatsapp.net"),
        "WhatsApp avatar owner",
    )?;
    let av_dbg = format!("{wa_av:?}");
    check(
        av_dbg.contains("<redacted>") && !av_dbg.contains("SECRET_TOK"),
        "sidecar avatar Debug redacts signed URL",
    )?;

    let hidden_line = r#"{
        "type": "avatar_upserted",
        "platform": "whats_app",
        "owner": "5511@s.whatsapp.net",
        "avatar": null
    }"#;
    check(
        matches!(
            serde_json::from_str::<ProviderEvent>(hidden_line)?,
            ProviderEvent::AvatarUpserted { avatar: None, .. }
        ),
        "privacy-hidden WhatsApp avatar decodes as None",
    )?;

    let msg_with_sender = r#"{
        "type": "message_received",
        "message": {
            "platform": "instagram",
            "room_id": "340282366",
            "id": "mid.1",
            "timestamp": 1700000000000,
            "is_from_me": false,
            "sender_id": "1784140",
            "content": {"text": "hey"},
            "status": "read"
        }
    }"#;
    let ProviderEvent::MessageReceived { message: ig_msg } =
        serde_json::from_str::<ProviderEvent>(msg_with_sender)?
    else {
        return Err(String::from("expected IG message_received").into());
    };
    check(
        ig_msg.sender_id() == Some(&RoomId::new("1784140")),
        "Instagram message preserves sender_id",
    )?;

    // Rotating CDN query tokens on Meta keep a stable version so AvatarQueue skips refetch.
    let v_a = url_path_version("https://scontent.xx.fbcdn.net/v/p1.jpg?oh=TOKEN1&oe=1");
    let v_b = url_path_version("https://scontent.xx.fbcdn.net/v/p1.jpg?oh=TOKEN2&oe=2");
    check(v_a == v_b, "Meta CDN token rotation keeps identical version")?;
    let mut queue = AvatarQueue::new();
    let ig_owner = AvatarOwner {
        platform: Platform::Instagram,
        room: RoomId::new("340282366"),
        version: v_a,
    };
    check(
        queue.tick(std::slice::from_ref(&ig_owner)).len() == 1,
        "initial version triggers fetch",
    )?;
    queue.confirm(&ig_owner);
    let rotated = AvatarOwner {
        version: v_b,
        ..ig_owner
    };
    check(
        queue.tick(std::slice::from_ref(&rotated)).is_empty(),
        "confirmed same-path URL skips refetch across token rotation",
    )?;

    // Plain http URL refused without leaking the URL in the error message.
    let http_media = MediaRef {
        platform: Platform::Instagram,
        room_id: RoomId::new("1"),
        message_id: MessageId::new("avatar:1:v1"),
        kind: MediaKind::Image,
        mime: None,
        size_bytes: None,
        width: None,
        height: None,
        duration_ms: None,
        file_name: None,
        thumbnail: None,
        source: MediaSource::Url {
            url: String::from("http://evil.example/a?secret=999"),
        },
    };
    let err = AvatarUrlFetcher
        .fetch(&http_media, MediaVariant::Avatar, &dest_for_writer, &mut progress, &|| false)
        .err()
        .ok_or("plain http avatar must be refused")?;
    check(
        !format!("{err}").contains("secret=999"),
        "error message never leaks avatar URL",
    )?;

    println!("sidecar media_smoke: OK");
    Ok(())
}
