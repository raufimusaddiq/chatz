//! T-49 runtime check: the provider's pure rules against recorded/fixture
//! protocol data. No network, no runtime: the gate runs this example.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use chat_core::{
    AuthState, ChatProvider, MediaError, MediaFetcher, MediaKind, MediaRef, MediaSource,
    MediaVariant, MessageContent, MessageId, MessageStatus, Platform, ProviderEvent, RoomId,
    WhatsAppBackend, backend_from_preference, settings_backend_switch, whatsapp_backend_selection,
};
use provider_sidecar::logs::redact_log_line;
use provider_sidecar::{SYNC_HISTORY_WAIT_MS, SYNC_QUIET_MS, sync_history_missing, sync_quiet_completes};
use provider_whatsapp::appstate::{
    AppStateTracker, archive_update_events, contact_update_events, group_room_event,
    mute_update_events, parse_patch_name, pin_update_events,
};
use provider_whatsapp::history::{
    FetchPlan, HISTORY_FETCH_TIMEOUT_MS, HISTORY_MINUTE_CAP, HISTORY_ROOM_WINDOW_MS,
    HistoryFetchTracker,
};
use provider_whatsapp::logs::NativeLogger;
use provider_whatsapp::media::{
    CappedAtomicWriter, WhatsAppFetcherHandle, atomic_temp_path, extract_media_ref,
    prepare_full_download, validate_cache_destination,
};
use provider_whatsapp::{
    HistoryWindow, NameBook, apply_relink_cleanup, avatar_event_from_lookup, content_of,
    history_sync_events, jid_label, live_message_events, receipt_status, room_title,
    send_ack_event, send_failed_event, sender_label, truncate_text, wa_history_window_complete,
    wa_native_auth_start,
};
use whatsapp_rust::download::{DownloadUtils, MediaType};
use whatsapp_rust::prelude::*;
use whatsapp_rust::protobuf::MessageField;
use whatsapp_rust::wacore::types::presence::ReceiptType;
use whatsapp_rust::wacore::upload::encrypt_media;
use whatsapp_rust::{ProfilePicture, ProfilePictureLookup, WAPatchName};

fn check(condition: bool, what: &str) {
    assert!(condition, "{what}");
}

fn find_text(events: &[ProviderEvent]) -> Option<String> {
    events.iter().find_map(|event| match event {
        ProviderEvent::MessageReceived { message } => match message.content() {
            MessageContent::Text(text) => Some(text.clone()),
            _ => None,
        },
        _ => None,
    })
}

fn main() {
    // Item 9: the native whatsapp-rust worker has no reaction primitive; the
    // UI reports it instead of dispatching (capability gate).
    check(
        !<provider_whatsapp::WhatsAppProvider as ChatProvider>::SUPPORTS_REACTIONS,
        "the native WhatsApp worker has no reaction primitive",
    );

    // --- session reuse vs re-link (wa_native_auth_start laws) ---
    check(
        wa_native_auth_start(true) == AuthState::Connected,
        "a stored session restores Connected",
    );
    check(
        wa_native_auth_start(false) == AuthState::WaitingForQr,
        "a fresh store waits for a QR scan",
    );

    // --- history completion (wa_history_window_complete laws) ---
    check(
        wa_history_window_complete(true, true, 0),
        "bootstrap + recent completes without 100%",
    );
    check(
        wa_history_window_complete(false, false, 100),
        "reported 100% completes",
    );
    check(
        !wa_history_window_complete(true, false, 50),
        "one chunk type at 50% does not complete",
    );
    let mut window = HistoryWindow::default();
    window.observe(Some(wa::history_sync::HistorySyncType::INITIAL_BOOTSTRAP));
    check(!window.complete_with(50), "bootstrap alone is not complete");
    window.observe(Some(wa::history_sync::HistorySyncType::RECENT));
    check(window.complete_with(0), "bootstrap + recent is complete");

    // --- backend selection (whatsapp_backend_* laws, T-50 Native default) ---
    check(
        WhatsAppBackend::default() == WhatsAppBackend::Native,
        "Native is the default WhatsApp backend",
    );
    check(
        whatsapp_backend_selection(Some("native"), WhatsAppBackend::Sidecar)
            == WhatsAppBackend::Native,
        "env native wins",
    );
    check(
        whatsapp_backend_selection(Some("sidecar"), WhatsAppBackend::Native)
            == WhatsAppBackend::Sidecar,
        "env sidecar fallback wins when explicitly requested",
    );
    check(
        whatsapp_backend_selection(Some("junk"), WhatsAppBackend::Sidecar)
            == WhatsAppBackend::Native,
        "unknown env falls back to Native",
    );
    check(
        whatsapp_backend_selection(None, WhatsAppBackend::Sidecar) == WhatsAppBackend::Sidecar,
        "stored sidecar is followed",
    );
    check(
        backend_from_preference("sidecar") == WhatsAppBackend::Sidecar
            && backend_from_preference("native") == WhatsAppBackend::Native
            && backend_from_preference("junk") == WhatsAppBackend::Native,
        "stored names parse leniently with Native fallback",
    );

    // --- the Settings fallback switch (settings_backend_switch_* laws, T-12) ---
    let switched =
        settings_backend_switch(None, WhatsAppBackend::Native, WhatsAppBackend::Sidecar);
    check(
        switched == WhatsAppBackend::Sidecar,
        "the switch persists the picked backend into the stored setting",
    );
    check(
        settings_backend_switch(
            Some("native"),
            WhatsAppBackend::Native,
            WhatsAppBackend::Sidecar,
        ) == WhatsAppBackend::Sidecar,
        "the env override never blocks the stored write",
    );
    check(
        whatsapp_backend_selection(None, switched) == WhatsAppBackend::Sidecar,
        "after a switch the next start follows the stored choice",
    );
    check(
        whatsapp_backend_selection(Some("native"), switched) == WhatsAppBackend::Native,
        "the env override beats the stored switch at startup",
    );

    // --- a recorded HistorySync fixture through the production handler ---
    let mut sync = wa::HistorySync::default();
    sync.sync_type = wa::history_sync::HistorySyncType::INITIAL_BOOTSTRAP;
    let mut pushname = wa::Pushname::default();
    pushname.id = Some("5511@s.whatsapp.net".to_owned());
    pushname.pushname = Some("Ada Push".to_owned());
    sync.pushnames.push(pushname);
    let mut contact = wa::InlineContact::default();
    contact.pn_jid = Some("5511@s.whatsapp.net".to_owned());
    contact.full_name = Some("Ada Lovelace".to_owned());
    contact.first_name = Some("Ada".to_owned());
    sync.inline_contacts.push(contact);
    let mut conversation = wa::Conversation::default();
    conversation.id = "5511@s.whatsapp.net".to_owned();
    conversation.name = Some("Ada Lovelace".to_owned());
    let mut web = wa::WebMessageInfo::default();
    let mut key = wa::MessageKey::default();
    key.id = Some("MSG1".to_owned());
    key.from_me = Some(false);
    key.participant = Some("5511@s.whatsapp.net".to_owned());
    web.key = MessageField::some(key);
    let mut body = wa::Message::default();
    body.conversation = Some("hello from the phone".to_owned());
    web.message = MessageField::some(body);
    web.message_timestamp = Some(1_700_000_000);
    let mut item = wa::HistorySyncMsg::default();
    item.message = MessageField::some(web);
    conversation.messages.push(item);
    sync.conversations.push(conversation);

    let mut names = NameBook::default();
    let mut window = HistoryWindow::default();
    let events = history_sync_events(&sync, &mut names, &mut window);

    let contacts = events
        .iter()
        .filter(|event| matches!(event, ProviderEvent::ContactUpserted { .. }))
        .count();
    check(contacts == 1, "one contact_upserted from inline contacts");
    let rooms: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::RoomUpserted { room } => Some(room),
            _ => None,
        })
        .collect();
    check(
        !rooms.is_empty() && rooms.iter().all(|room| room.name == "Ada Lovelace"),
        "every room title is the learned full name",
    );
    check(
        find_text(&events).as_deref() == Some("hello from the phone"),
        "the history body survives",
    );
    check(window.bootstrap, "the fixture's bootstrap chunk is recorded");
    // A RECENT chunk finishes the window (the law's deterministic signal).
    sync.conversations.clear();
    sync.pushnames.clear();
    sync.inline_contacts.clear();
    sync.sync_type = wa::history_sync::HistorySyncType::RECENT;
    let events = history_sync_events(&sync, &mut names, &mut window);
    check(events.is_empty(), "an empty recent chunk emits nothing");
    check(window.complete_with(0), "bootstrap + recent is complete");

    // --- send/ack correlation (T-29 pipeline) ---
    let room = chat_core::RoomId::new("5511@s.whatsapp.net");
    let req = MessageId::new("wa-req-1");
    let ack = send_ack_event(&room, &req, "SERVERID", "hi");
    match &ack {
        ProviderEvent::SendAck {
            req_id, message, ..
        } => {
            check(req_id == &req, "the ack carries the request id");
            check(
                message.id() == &MessageId::new("SERVERID"),
                "the ack carries the real server id",
            );
            check(message.is_from_me(), "the ack is from me");
            check(
                message.status() == MessageStatus::Sent,
                "the ack status is Sent",
            );
        }
        _ => check(false, "send_ack_event produces a SendAck"),
    }
    let failed = send_failed_event(&room, &req);
    check(
        matches!(
            &failed,
            ProviderEvent::MessageStatusUpdated {
                status: MessageStatus::Failed,
                ..
            }
        ),
        "a failed send reports Failed against the request id",
    );

    // --- live-message shape parity with the sidecar ---
    let live = live_message_events(
        "1203@g.us",
        "LIVE1",
        1_700_000_000_000,
        false,
        "99:2@s.whatsapp.net",
        "Grace",
        MessageContent::Text(String::from("yo")),
        &names,
    );
    check(live.len() == 2, "one live message emits room + message");
    check(
        live
            .first()
            .is_some_and(|event| {
                matches!(
                    event,
                    ProviderEvent::RoomUpserted { room }
                        if room.platform == Platform::WhatsApp && room.name == "Group"
                )
            }),
        "an unknown group room is labeled by JID kind, never a raw JID",
    );
    check(
        live
            .iter()
            .skip(1)
            .any(|event| {
                matches!(
                    event,
                    ProviderEvent::MessageReceived { message }
                        if message.sender_name() == Some("Grace")
                            && message.sender_id() == Some(&chat_core::RoomId::new("99@s.whatsapp.net"))
                            && message.status() == MessageStatus::Read
                )
            }),
        "the push name labels the sender, incoming is Read, and device JID is normalized",
    );

    // --- content mapping + labels + truncation ---
    let mut text_message = wa::Message::default();
    text_message.conversation = Some("plain".to_owned());
    check(
        content_of(&text_message) == MessageContent::Text(String::from("plain")),
        "conversation maps to Text",
    );
    let mut image_message = wa::Message::default();
    let mut image = wa::message::ImageMessage::default();
    image.url = Some("https://cdn.example/img".to_owned());
    image_message.image_message = MessageField::some(image);
    check(
        content_of(&image_message) == MessageContent::Image { url: String::from("https://cdn.example/img") },
        "image maps to a typed placeholder",
    );
    let mut document_message = wa::Message::default();
    let mut document = wa::message::DocumentMessage::default();
    document.file_name = Some("report.pdf".to_owned());
    document.file_length = Some(1234);
    document_message.document_message = MessageField::some(document);
    check(
        content_of(&document_message)
            == MessageContent::File {
                name: String::from("report.pdf"),
                size: 1234,
                path: None,
            },
        "document maps to a typed placeholder",
    );
    check(
        content_of(&wa::Message::default()) == MessageContent::Unsupported,
        "an empty message is Unsupported",
    );
    check(
        jid_label("1203@g.us") == "Group"
            && jid_label("5511@s.whatsapp.net") == "+5511"
            && jid_label("") == "Unknown",
        "jid_label never returns a raw JID",
    );
    check(
        room_title(&names, "5511@s.whatsapp.net") == "Ada Lovelace"
            && sender_label(&names, "5511@s.whatsapp.net", "", false) == "Ada Lovelace"
            && sender_label(&names, "77@s.whatsapp.net", "", true) == "You",
        "names resolve full > push, own sends are You",
    );
    let long = "x".repeat(70_000);
    let truncated = truncate_text(&long);
    check(
        truncated.len() <= 64 * 1024 && truncated.ends_with("..."),
        "truncate_text caps at 64 KiB with an ellipsis",
    );

    // --- receipts ---
    check(
        receipt_status(&ReceiptType::Read) == Some(MessageStatus::Read)
            && receipt_status(&ReceiptType::ReadSelf) == Some(MessageStatus::Read)
            && receipt_status(&ReceiptType::Delivered) == Some(MessageStatus::Delivered)
            && receipt_status(&ReceiptType::Played).is_none(),
        "receipts map to Read/Delivered, others change nothing",
    );

    // --- redaction: no JID user parts, no QR payloads ---
    let redacted = redact_log_line("whatsapp: chat 5511998877@s.whatsapp.net updated");
    check(
        !redacted.contains("5511998877") && redacted.contains("***@s.whatsapp.net"),
        "log lines mask JID user parts",
    );
    let qr_line = redact_log_line("qr payload 2@yIca2zMDF0...");
    check(
        !qr_line.contains("yIca") && qr_line.contains("redacted"),
        "log lines never echo a QR payload",
    );

    // --- T-47: profile picture lookup mapping & privacy handling ---
    let found = ProfilePictureLookup::Found(ProfilePicture {
        id: String::from("170001"),
        url: String::from("https://pps.whatsapp.net/v/pic.jpg?oh=PRIVATE"),
        direct_path: None,
        hash: None,
    });
    match avatar_event_from_lookup(&room, &found) {
        Some(ProviderEvent::AvatarUpserted {
            avatar: Some(av), ..
        }) => {
            check(av.version == "170001", "found pic keeps id version");
            let dbg = format!("{av:?}");
            check(
                dbg.contains("<redacted>") && !dbg.contains("PRIVATE"),
                "found WhatsApp AvatarRef redacts signed query",
            );
        }
        _ => check(false, "Found picture emits AvatarUpserted(Some)"),
    }
    check(
        matches!(
            avatar_event_from_lookup(&room, &ProfilePictureLookup::NotFound),
            Some(ProviderEvent::AvatarUpserted { avatar: None, .. })
        ),
        "NotFound emits AvatarUpserted(None)",
    );
    check(
        matches!(
            avatar_event_from_lookup(&room, &ProfilePictureLookup::NotAuthorized),
            Some(ProviderEvent::AvatarUpserted { avatar: None, .. })
        ),
        "NotAuthorized clears privacy-hidden avatar",
    );
    check(
        avatar_event_from_lookup(&room, &ProfilePictureLookup::Unchanged).is_none(),
        "Unchanged emits no event",
    );

    // --- Item 19: explicit room open enqueues a whole-chat MarkRead ---
    {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<provider_whatsapp::WhatsAppCommand>(4);
        let provider = provider_whatsapp::WhatsAppProvider::new(tx);
        let open_room = chat_core::RoomId::new("5511@s.whatsapp.net");
        check(
            provider.mark_read(open_room.clone()).is_ok(),
            "native mark_read enqueues without a worker",
        );
        match rx.try_recv() {
            Ok(provider_whatsapp::WhatsAppCommand::MarkRead { room }) => {
                check(room == open_room, "native mark_read carries the opened room");
            }
            _ => check(false, "native mark_read enqueues MarkRead"),
        }
    }

    // --- T-50 feature parity fixtures ---
    check_app_state_parity();
    check_on_demand_history_parity();
    check_sync_watchdog_and_relink_parity();
    check_media_extraction_decrypt_and_caps();
    check_redacting_log_sink();

    println!("WHATSAPP SMOKE OK");
}

fn smoke_temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("chatmux-{label}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).ok();
    dir
}

fn check_app_state_parity() {
    let mut names = NameBook::default();
    let mut tracker = AppStateTracker::default();
    let mut action = wa::sync_action_value::ContactAction::default();
    action.full_name = Some(String::from("Grace Hopper"));
    action.first_name = Some(String::from("Grace"));
    let evs = contact_update_events("1999@s.whatsapp.net", &action, &mut names, &mut tracker);
    check(
        evs.iter().any(|e| matches!(
            e,
            ProviderEvent::ContactUpserted {
                full_name: Some(full),
                push_name: Some(push),
                ..
            } if full == "Grace Hopper" && push == "Grace"
        )),
        "ContactUpdate emits ContactUpserted with full + push names",
    );
    check(
        evs.iter().any(|e| matches!(
            e,
            ProviderEvent::RoomUpserted { room } if room.name == "Grace Hopper"
        )),
        "ContactUpdate seeds room with full name",
    );

    let mut pin = wa::sync_action_value::PinAction::default();
    pin.pinned = Some(true);
    let pinned = pin_update_events("1999@s.whatsapp.net", &pin, &names, &mut tracker);
    check(
        pinned.iter().any(|e| matches!(
            e,
            ProviderEvent::DialogUpserted {
                pinned: true,
                archived: false,
                ..
            }
        )),
        "PinUpdate marks room pinned via DialogUpserted",
    );

    let mut arch = wa::sync_action_value::ArchiveChatAction::default();
    arch.archived = Some(true);
    let archived = archive_update_events("1999@s.whatsapp.net", &arch, &names, &mut tracker);
    check(
        archived.iter().any(|e| matches!(
            e,
            ProviderEvent::DialogUpserted {
                pinned: true,
                archived: true,
                ..
            }
        )),
        "ArchiveUpdate preserves pinned while setting archived",
    );

    let mut mute = wa::sync_action_value::MuteAction::default();
    mute.muted = Some(true);
    mute.mute_end_timestamp = Some(1_700_000_123);
    let muted = mute_update_events("1999@s.whatsapp.net", &mute, &names, &mut tracker);
    check(
        muted.iter().any(|e| matches!(
            e,
            ProviderEvent::DialogMuted {
                mute_until: Some(1_700_000_123_000),
                ..
            }
        )),
        "MuteUpdate emits DialogMuted in millis",
    );

    let group = group_room_event("1203@g.us", "Engineering", &mut names, &mut tracker);
    check(
        matches!(
            group,
            Some(ProviderEvent::RoomUpserted { room }) if room.name == "Engineering"
        ),
        "participating group subject upserts RoomUpserted",
    );
    check(
        tracker.claim_sync_slot() && !tracker.claim_sync_slot(),
        "afterConnect cooldown blocks immediate duplicate resync",
    );
    check(
        parse_patch_name("critical_block") == Some(WAPatchName::CriticalBlock)
            && parse_patch_name("critical_unblock_low") == Some(WAPatchName::CriticalUnblockLow)
            && parse_patch_name("regular_high") == Some(WAPatchName::RegularHigh)
            && parse_patch_name("regular_low") == Some(WAPatchName::RegularLow)
            && parse_patch_name("regular") == Some(WAPatchName::Regular)
            && parse_patch_name("unknown").is_none(),
        "all app state collection names parse cleanly",
    );
}

fn check_on_demand_history_parity() {
    let mut history = HistoryFetchTracker::default();
    let room = RoomId::new("5511@s.whatsapp.net");
    check(
        history.begin_fetch(&room, 10_000) == FetchPlan::SettleZero,
        "fetch without anchor settles immediately with 0 rows",
    );
    history.record_message(&room, "M2", false, 2_000);
    history.record_message(&room, "M1", true, 1_000);
    match history.begin_fetch(&room, 10_000) {
        FetchPlan::Request(cursor) => {
            check(
                cursor.id == "M1" && cursor.from_me && cursor.timestamp_ms == 1_000,
                "oldest cursor picks lowest timestamp",
            );
        }
        FetchPlan::SettleZero => check(false, "fetch with cursor must issue request"),
    }
    check(
        history.begin_fetch(&room, 10_500) == FetchPlan::SettleZero,
        "in-flight duplicate fetch settles immediately",
    );
    let mut counts = BTreeMap::new();
    counts.insert(room.clone(), 42);
    let settled = history.settle_on_demand(&counts);
    check(
        settled.len() == 1
            && matches!(
                settled.first(),
                Some(ProviderEvent::HistoryFetchDone { rows: 42, .. })
            ),
        "ON_DEMAND settles pending room with row count",
    );
    check(
        history.begin_fetch(&room, 10_000 + HISTORY_ROOM_WINDOW_MS - 1) == FetchPlan::SettleZero,
        "per-room throttle blocks immediate repeat fetch",
    );
    match history.begin_fetch(&room, 10_000 + HISTORY_ROOM_WINDOW_MS + 1) {
        FetchPlan::Request(_) => {}
        FetchPlan::SettleZero => check(false, "after window throttle lifts"),
    }
    let expired = history.sweep_expired(
        10_000 + HISTORY_ROOM_WINDOW_MS + 1 + HISTORY_FETCH_TIMEOUT_MS,
    );
    check(
        expired.len() == 1
            && matches!(
                expired.first(),
                Some(ProviderEvent::HistoryFetchDone { rows: 0, .. })
            ),
        "timeout watchdog settles expired fetch with 0 rows",
    );
    check(
        history
            .sweep_expired(100_000)
            .is_empty(),
        "already settled fetch never settles twice",
    );

    let mut burst = HistoryFetchTracker::default();
    for i in 0..HISTORY_MINUTE_CAP {
        let r = RoomId::new(format!("r{i}@s.whatsapp.net"));
        burst.record_message(&r, "M", false, 1_000);
        check(
            matches!(burst.begin_fetch(&r, 100_000 + i64::from(i)), FetchPlan::Request(_)),
            "burst allows up to minute cap",
        );
    }
    let overflow = RoomId::new("overflow@s.whatsapp.net");
    burst.record_message(&overflow, "M", false, 1_000);
    check(
        burst.begin_fetch(&overflow, 100_100) == FetchPlan::SettleZero,
        "minute cap throttles excess on-demand history requests",
    );
}

fn check_sync_watchdog_and_relink_parity() {
    check(
        !sync_quiet_completes(25_000, 10_000, SYNC_QUIET_MS)
            && sync_quiet_completes(10_000 + SYNC_QUIET_MS, 10_000, SYNC_QUIET_MS)
            && !sync_quiet_completes(50_000, 0, SYNC_QUIET_MS),
        "quiet watchdog completes only after threshold with a chunk",
    );
    check(
        sync_history_missing(1_000 + SYNC_HISTORY_WAIT_MS, 1_000, SYNC_HISTORY_WAIT_MS, false, true)
            && !sync_history_missing(1_000 + SYNC_HISTORY_WAIT_MS, 1_000, SYNC_HISTORY_WAIT_MS, true, true)
            && !sync_history_missing(1_000 + SYNC_HISTORY_WAIT_MS, 1_000, SYNC_HISTORY_WAIT_MS, false, false),
        "fresh missing history errors while restored session never errors",
    );

    let dir = smoke_temp_dir("relink");
    let db = dir.join("wa-native.sqlite");
    let wal = db.with_extension("sqlite-wal");
    let shm = db.with_extension("sqlite-shm");
    std::fs::write(&db, b"session").ok();
    std::fs::write(&wal, b"wal").ok();
    std::fs::write(&shm, b"shm").ok();
    let (notice, next) = apply_relink_cleanup(&db, false, true);
    check(
        !db.exists() && !wal.exists() && !shm.exists(),
        "relink removes sqlite, wal, and shm files even on logout failure",
    );
    check(
        matches!(notice, Some(ProviderEvent::Notice { ref text, .. }) if text.contains("Linked devices")),
        "failed deregistration emits Linked devices manual removal Notice",
    );
    check(next == AuthState::WaitingForQr, "relink transitions to WaitingForQr");

    std::fs::write(&db, b"session").ok();
    let (ok_notice, ok_next) = apply_relink_cleanup(&db, true, false);
    check(
        ok_notice.is_none() && ok_next == AuthState::Disconnected && !db.exists(),
        "confirmed sign-out deletes local files without warning Notice",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn check_media_extraction_decrypt_and_caps() {
    let mut vid_msg = wa::Message::default();
    let mut vid = wa::message::VideoMessage::default();
    vid.direct_path = Some(String::from("/v/vid"));
    vid.mimetype = Some(String::from("video/mp4"));
    vid.file_length = Some(2048);
    vid.seconds = Some(12);
    vid.width = Some(1280);
    vid.height = Some(720);
    vid.jpeg_thumbnail = Some(vec![1, 2, 3]);
    vid.media_key = Some(vec![7; 32]);
    vid.file_sha256 = Some(vec![8; 32]);
    vid.file_enc_sha256 = Some(vec![9; 32]);
    vid_msg.video_message = MessageField::some(vid);
    let vid_ref = extract_media_ref(&vid_msg, "1203@g.us", "VID1");
    check(
        matches!(
            vid_ref,
            Some(MediaRef {
                kind: MediaKind::Video,
                duration_ms: Some(12_000),
                thumbnail: Some(_),
                ..
            })
        ),
        "extract_media_ref maps VideoMessage + duration + thumbnail",
    );

    let mut voice_msg = wa::Message::default();
    let mut aud = wa::message::AudioMessage::default();
    aud.ptt = Some(true);
    aud.seconds = Some(5);
    aud.direct_path = Some(String::from("/v/ptt"));
    aud.media_key = Some(vec![5; 32]);
    voice_msg.audio_message = MessageField::some(aud);
    check(
        matches!(
            extract_media_ref(&voice_msg, "1203@g.us", "PTT1"),
            Some(MediaRef {
                kind: MediaKind::Voice,
                duration_ms: Some(5_000),
                ..
            })
        ),
        "extract_media_ref maps ptt AudioMessage to Voice",
    );

    let mut sticker_msg = wa::Message::default();
    let mut st = wa::message::StickerMessage::default();
    st.png_thumbnail = Some(vec![9, 8]);
    st.direct_path = Some(String::from("/v/st"));
    st.media_key = Some(vec![4; 32]);
    sticker_msg.sticker_message = MessageField::some(st);
    check(
        matches!(
            extract_media_ref(&sticker_msg, "1203@g.us", "ST1"),
            Some(MediaRef {
                kind: MediaKind::Sticker,
                thumbnail: Some(_),
                ..
            })
        ),
        "extract_media_ref maps StickerMessage + png thumbnail",
    );

    // Real encrypted payload -> streaming decrypt via CappedAtomicWriter + atomic publish.
    let cache_root = smoke_temp_dir("media-cache");
    let dest = cache_root.join("photo.bin");
    let escaped = cache_root.join("..").join("evil.bin");
    check(
        matches!(
            validate_cache_destination(&escaped, Some(&cache_root)),
            Err(MediaError::EscapedCache)
        ),
        "cache destination rejects path traversal",
    );
    let oversized_ref = MediaRef {
        platform: Platform::WhatsApp,
        room_id: RoomId::new("5511@s.whatsapp.net"),
        message_id: MessageId::new("BIG1"),
        kind: MediaKind::Image,
        mime: Some(String::from("image/jpeg")),
        size_bytes: Some(MediaKind::Image.max_download_bytes().saturating_add(1)),
        width: None,
        height: None,
        duration_ms: None,
        file_name: None,
        thumbnail: None,
        source: MediaSource::WhatsApp {
            direct_path: String::from("/v/big"),
            media_key: String::from("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
            file_enc_sha256: String::from("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
            file_sha256: String::from("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
            file_length: MediaKind::Image.max_download_bytes().saturating_add(1),
            media_type: String::from("image"),
        },
    };
    check(
        matches!(
            prepare_full_download(&oversized_ref, &dest, Some(&cache_root)),
            Err(MediaError::TooLarge { kind: MediaKind::Image })
        ),
        "oversized advertised attachment rejected before download",
    );
    let fetcher = WhatsAppFetcherHandle::new();
    let thumb_res = fetcher.fetch(
        &oversized_ref,
        MediaVariant::Thumb,
        &dest,
        &mut |_, _| {},
        &|| false,
    );
    check(thumb_res.is_err(), "Thumb variant reports inline-only error");

    let plaintext = b"hello decrypted whatsapp attachment bytes!";
    if let Ok(enc) = encrypt_media(plaintext, MediaType::Image) {
        let tmp_ok = atomic_temp_path(&dest);
        let exceeded = Arc::new(AtomicBool::new(false));
        let Ok(mut writer) =
            CappedAtomicWriter::create(&tmp_ok, 128, MediaKind::Image, Arc::clone(&exceeded))
        else {
            check(false, "create capped writer");
            return;
        };
        let dec = DownloadUtils::decrypt_stream_to_writer(
            Cursor::new(&enc.data_to_upload),
            &enc.media_key,
            MediaType::Image,
            &mut writer,
        );
        check(
            dec.is_ok() && !exceeded.load(std::sync::atomic::Ordering::Relaxed),
            "streaming AES-CBC decrypt within cap succeeds",
        );
        drop(writer);
        std::fs::rename(&tmp_ok, &dest).ok();
        let bytes = std::fs::read(&dest).unwrap_or_default();
        check(bytes == plaintext, "atomic publish yields exact decrypted bytes");

        // Now enforce a cap smaller than plaintext while streaming.
        let dest_over = cache_root.join("over.bin");
        let tmp_over = atomic_temp_path(&dest_over);
        let exceeded_over = Arc::new(AtomicBool::new(false));
        let Ok(mut small_writer) = CappedAtomicWriter::create(
            &tmp_over,
            10,
            MediaKind::Image,
            Arc::clone(&exceeded_over),
        ) else {
            check(false, "create tight capped writer");
            return;
        };
        let over_res = DownloadUtils::decrypt_stream_to_writer(
            Cursor::new(&enc.data_to_upload),
            &enc.media_key,
            MediaType::Image,
            &mut small_writer,
        );
        drop(small_writer);
        let _ = std::fs::remove_file(&tmp_over);
        check(
            over_res.is_err() && exceeded_over.load(std::sync::atomic::Ordering::Relaxed),
            "streaming cap aborts decrypt above cap before publishing",
        );
        check(
            !dest_over.exists(),
            "cap failure never publishes partial destination file",
        );
    }
    let _ = std::fs::remove_dir_all(&cache_root);
}

fn check_redacting_log_sink() {
    let logs_dir = smoke_temp_dir("logs");
    let logger = NativeLogger::open(Some(&logs_dir));
    logger.line("qr payload 2@SECRET_QR_VALUE,abc");
    logger.line("whatsapp chat 551199887766@s.whatsapp.net synced");
    logger.event(&ProviderEvent::AuthChanged {
        platform: Platform::WhatsApp,
        state: AuthState::WaitingForQr,
        detail: Some(String::from("2@SECRET_QR_VALUE")),
        flow_id: None,
    });
    let native_log = std::fs::read_to_string(logs_dir.join("whatsapp-native.log")).unwrap_or_default();
    let app_log = std::fs::read_to_string(logs_dir.join("app.log")).unwrap_or_default();
    check(
        !native_log.contains("SECRET_QR_VALUE")
            && !native_log.contains("551199887766")
            && native_log.contains("***@s.whatsapp.net"),
        "whatsapp-native.log redacts QR payloads and JID user parts",
    );
    check(
        !app_log.contains("SECRET_QR_VALUE") && app_log.contains("WaitingForQr"),
        "app.log records WaitingForQr without leaking QR payload",
    );
    let _ = std::fs::remove_dir_all(&logs_dir);
}