//! Recorded-payload checks for Slack `files[]` extraction. No network.

use std::error::Error;

use chat_core::{MediaKind, MediaSource, MessageId, Platform, RoomId};
use provider_slack::media::media_ref;
use slack_morphism::prelude::*;
use url::Url;

fn check(condition: bool, message: &str) -> Result<(), Box<dyn Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.to_owned().into())
    }
}

fn empty_flags() -> SlackFileFlags {
    SlackFileFlags {
        editable: None,
        is_external: None,
        is_public: None,
        public_url_shared: None,
        display_as_bot: None,
        is_starred: None,
        has_rich_preview: None,
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let url = Url::parse("https://files.slack.com/files-pri/T1-F1/cat.png")?;
    let file = SlackFile::new(SlackFileId("F1".to_owned()), empty_flags())
        .with_name("cat.png".to_owned())
        .with_mimetype(SlackMimeType("image/png".to_owned()))
        .with_url_private(url.clone());

    let room = RoomId::new("C1");
    let id = MessageId::new("1700000000.000100");
    let expected_url = url.to_string();
    let media = media_ref(Platform::Slack, &room, &id, Some(&[file]))
        .ok_or("Slack file was not extracted")?;
    check(media.kind == MediaKind::Image, "mimetype → image")?;
    check(media.file_name.as_deref() == Some("cat.png"), "file name")?;
    check(
        matches!(&media.source, MediaSource::Url { url } if url == &expected_url),
        "private URL is the source",
    )?;
    check(!media.key(chat_core::MediaVariant::Full).message_id.as_str().is_empty(), "key")?;

    // A file with no private URL is not downloadable and is skipped.
    let no_url = SlackFile::new(SlackFileId("F2".to_owned()), empty_flags())
        .with_name("secret.bin".to_owned());
    check(
        media_ref(Platform::Slack, &room, &id, Some(&[no_url])).is_none(),
        "file without url_private must be skipped",
    )?;

    // Video and audio classification.
    let video = SlackFile::new(SlackFileId("F3".to_owned()), empty_flags())
        .with_mimetype(SlackMimeType("video/mp4".to_owned()))
        .with_url_private(Url::parse("https://files.slack.com/v.mp4")?);
    let video_media = media_ref(Platform::Slack, &room, &id, Some(&[video]))
        .ok_or("video not extracted")?;
    check(video_media.kind == MediaKind::Video, "video kind")?;

    println!("slack media_smoke: OK");
    Ok(())
}
