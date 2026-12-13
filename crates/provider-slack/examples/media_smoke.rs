//! Recorded-payload checks for Slack `files[]` extraction. No network.

use std::error::Error;

use chat_core::{MediaKind, MediaSource, MessageId, Platform, RoomId};
use provider_slack::media::{
    media_ref, should_send_bearer, slack_url_allowed, team_avatar, user_avatar,
};
use provider_slack::{dm_partner_avatar, event_message, history_message};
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

    // The Authorization header is only added for an allowlisted https host;
    // an evil host or an evil redirect target is refused before any header.
    check(
        slack_url_allowed("https://files.slack.com/files-pri/T-F/x.png"),
        "Slack file host must be allowed",
    )?;
    check(
        slack_url_allowed("https://team.slack.com/files/x"),
        "workspace subdomain must be allowed",
    )?;
    check(
        slack_url_allowed("https://files.slack-edge.com/x"),
        "Slack edge host must be allowed",
    )?;
    check(!slack_url_allowed("https://evil.example/x.png"), "evil host must be refused")?;
    check(
        !slack_url_allowed("https://files.slack.com.evil.example/x.png"),
        "suffix spoof must be refused",
    )?;
    check(
        !slack_url_allowed("http://files.slack.com/x.png"),
        "plain http must be refused",
    )?;
    check(
        !slack_url_allowed("https://slack.com.evil.example/x"),
        "an evil redirect target must be refused",
    )?;

    // T-47: users.info + team.info avatar extraction and bearer-header isolation.
    let users_info_json = r#"{
        "user": {
            "id": "U01ABC",
            "profile": {
                "avatar_hash": "g1234567890",
                "image_48": "https://avatars.slack-edge.com/2026-01-01/48.png",
                "image_72": "https://avatars.slack-edge.com/2026-01-01/72.png"
            }
        }
    }"#;
    let user_resp: SlackApiUsersInfoResponse = serde_json::from_str(users_info_json)?;
    let user_av = user_avatar(&user_resp.user).ok_or("Slack user avatar not extracted")?;
    check(user_av.owner == RoomId::new("U01ABC"), "user avatar owner")?;
    check(user_av.version == "g1234567890", "user avatar_hash version")?;
    check(
        user_av.url.as_deref() == Some("https://avatars.slack-edge.com/2026-01-01/48.png"),
        "user prefers image_48",
    )?;

    let team_info_json = r#"{
        "team": {
            "id": "T01XYZ",
            "name": "ChatMux",
            "icon": {
                "image_68": "https://a.slack-edge.com/team/68.png",
                "image_88": "https://a.slack-edge.com/team/88.png"
            }
        }
    }"#;
    let team_resp: SlackApiTeamInfoResponse = serde_json::from_str(team_info_json)?;
    let chan_av =
        team_avatar(RoomId::new("C01CHAN"), &team_resp.team).ok_or("team icon not extracted")?;
    check(
        chan_av.url.as_deref() == Some("https://a.slack-edge.com/team/68.png"),
        "channel uses workspace icon",
    )?;
    check(
        should_send_bearer(
            "https://avatars.slack-edge.com/2026-01-01/48.png",
            "xoxb-secret",
        ),
        "bearer allowed on slack-edge",
    )?;
    check(
        !should_send_bearer("https://secure.gravatar.com/avatar/abc", "xoxb-secret"),
        "bearer never sent to non-Slack avatar hosts",
    )?;

    // T-47 review: own Slack messages (is_from_me) must not attribute self_user's
    // avatar to a DM room_id; partner messages do.
    let self_event_json = r#"{
        "type": "message",
        "channel": "D01DM",
        "ts": "1700000000.000100",
        "text": "my own echo",
        "user": "U_SELF",
        "user_profile": {
            "avatar_hash": "hself",
            "image_48": "https://avatars.slack-edge.com/self.png"
        }
    }"#;
    let self_body: SlackEventCallbackBody = serde_json::from_str(self_event_json)?;
    let (self_msg, self_inline) = event_message(&self_body, Some("U_SELF"), None)
        .ok_or("self Slack event did not parse")?;
    check(self_msg.is_from_me(), "self event marked is_from_me")?;
    check(self_msg.sender_id().is_none(), "self event has no sender_id")?;
    check(
        self_inline.is_none(),
        "self event must not emit inline avatar for DM room",
    )?;

    let self_hist_json = r#"{
        "ts": "1700000000.000150",
        "text": "my history msg",
        "user": "U_SELF",
        "user_profile": {
            "avatar_hash": "hself",
            "image_48": "https://avatars.slack-edge.com/self.png"
        }
    }"#;
    let self_hist: SlackHistoryMessage = serde_json::from_str(self_hist_json)?;
    let dm_room = RoomId::new("D01DM");
    let (self_hist_msg, self_hist_inline) =
        history_message(&dm_room, &self_hist, Some("U_SELF"), None)
            .ok_or("self Slack history did not parse")?;
    check(
        self_hist_msg.is_from_me() && self_hist_inline.is_none(),
        "self history message must not emit inline avatar",
    )?;

    let partner_hist_json = r#"{
        "ts": "1700000000.000200",
        "text": "partner msg",
        "user": "U_PARTNER",
        "user_profile": {
            "avatar_hash": "hpartner",
            "image_48": "https://avatars.slack-edge.com/partner.png"
        }
    }"#;
    let partner_hist: SlackHistoryMessage = serde_json::from_str(partner_hist_json)?;
    let (partner_msg, partner_inline) =
        history_message(&dm_room, &partner_hist, Some("U_SELF"), None)
            .ok_or("partner Slack history did not parse")?;
    check(!partner_msg.is_from_me(), "partner history not from me")?;
    check(
        partner_msg.sender_id() == Some(&RoomId::new("U_PARTNER")),
        "partner message sets sender_id",
    )?;
    let partner_av = partner_inline.ok_or("partner message should keep inline avatar")?;
    let dm_av = dm_partner_avatar(Some("U_SELF"), &dm_room, &partner_av)
        .ok_or("partner avatar should map to DM room")?;
    check(dm_av.owner == dm_room, "DM room gets partner avatar")?;

    let self_av = chat_core::AvatarRef {
        platform: Platform::Slack,
        owner: RoomId::new("U_SELF"),
        version: String::from("hself"),
        url: Some(String::from("https://avatars.slack-edge.com/self.png")),
    };
    check(
        dm_partner_avatar(Some("U_SELF"), &dm_room, &self_av).is_none(),
        "self_user avatar never overwrites DM partner room avatar",
    )?;

    println!("slack media_smoke: OK");
    Ok(())
}
