//! Recorded-payload checks for the sidecar media path: the additive
//! `message.media` JSON decodes into `MediaRef`, and the `download_media`
//! adapter writes through the cache `.part` path. No network, no account.

use std::error::Error;

use chat_core::{
    MediaFetcher, MediaKind, MediaSource, MediaVariant, ProviderEvent, SidecarCommand,
};
use provider_sidecar::media::SidecarFetcher;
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

    println!("sidecar media_smoke: OK");
    Ok(())
}
