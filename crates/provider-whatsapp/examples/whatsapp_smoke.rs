//! T-49 runtime check: the provider's pure rules against recorded/fixture
//! protocol data. No network, no runtime: the gate runs this example.

use chat_core::{
    AuthState, MessageContent, MessageId, MessageStatus, Platform, ProviderEvent,
    backend_from_preference, whatsapp_backend_selection, WhatsAppBackend,
};
use provider_sidecar::logs::redact_log_line;
use provider_whatsapp::{
    HistoryWindow, NameBook, avatar_event_from_lookup, content_of, history_sync_events,
    jid_label, live_message_events, receipt_status, room_title, send_ack_event, send_failed_event,
    sender_label, truncate_text, wa_history_window_complete, wa_native_auth_start,
};
use whatsapp_rust::{ProfilePicture, ProfilePictureLookup};
use whatsapp_rust::prelude::*;
use whatsapp_rust::protobuf::MessageField;
use whatsapp_rust::wacore::types::presence::ReceiptType;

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

    // --- backend selection (whatsapp_backend_* laws) ---
    check(
        whatsapp_backend_selection(Some("native"), WhatsAppBackend::Sidecar)
            == WhatsAppBackend::Native,
        "env native wins",
    );
    check(
        whatsapp_backend_selection(Some("sidecar"), WhatsAppBackend::Native)
            == WhatsAppBackend::Sidecar,
        "env sidecar wins",
    );
    check(
        whatsapp_backend_selection(Some("junk"), WhatsAppBackend::Native)
            == WhatsAppBackend::Sidecar,
        "unknown env falls back to Sidecar",
    );
    check(
        whatsapp_backend_selection(None, WhatsAppBackend::Native) == WhatsAppBackend::Native,
        "stored native is followed",
    );
    check(
        backend_from_preference("native") == WhatsAppBackend::Native
            && backend_from_preference("junk") == WhatsAppBackend::Sidecar,
        "stored names parse leniently",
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

    // --- the marker type is the L4 token's platform key ---
    println!("WHATSAPP SMOKE OK");
}