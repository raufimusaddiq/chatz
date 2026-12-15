//! DEBUG-ONLY demo dataset for headless screenshots (T-26).
//!
//! `mod demo` is compiled only under `cfg(debug_assertions)`, so a release
//! build has no seed at all: a platform that is not signed in shows the
//! sign-in state, never demo chats. The (platform, room id) pairs here must stay
//! inside `chat_core::DEMO_ROOMS`, which is what a release build deletes from an
//! older install once at startup.

use std::collections::BTreeSet;

use chat_core::{
    AppState, AuthState, DownloadState, MediaKey, MediaKind, MediaRef, MediaSource, MediaVariant,
    MessageContent, MessageId, MessageStatus, PeerKind, Platform, ProviderEvent, Room, RoomId,
    SyncPhase, UnifiedMessage,
};

use crate::media::{MediaTransfer, MediaUiState, generate_gradient_bmp, generate_sticker_bmp};

/// Fixed clock anchor passed by the caller; the newest demo message lands an
/// hour before `now` so relative times read naturally (today, this week, older).
const HOUR_MS: i64 = 3_600_000;
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;

enum Body {
    Text(&'static str),
    Image(&'static str),
    File(&'static str),
    ImageWithCaption {
        file_name: &'static str,
        caption: &'static str,
        width: u32,
        height: u32,
        top: [u8; 3],
        bottom: [u8; 3],
    },
    AlbumItem {
        file_name: &'static str,
        caption: Option<&'static str>,
        width: u32,
        height: u32,
        top: [u8; 3],
        bottom: [u8; 3],
    },
    Sticker,
    Video {
        file_name: &'static str,
        duration_ms: u64,
        size_bytes: u64,
    },
    Voice {
        duration_ms: u64,
        size_bytes: u64,
    },
    FileWithMeta {
        name: &'static str,
        size_bytes: u64,
    },
}

struct DemoMsg {
    from_me: bool,
    sender: &'static str,
    body: Body,
    status: MessageStatus,
}

struct DemoRoom {
    platform: Platform,
    id: &'static str,
    name: &'static str,
    msgs: &'static [DemoMsg],
}

const fn them(sender: &'static str, text: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::Text(text),
        status: MessageStatus::Read,
    }
}

const fn me(text: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: true,
        sender: "",
        body: Body::Text(text),
        status: MessageStatus::Delivered,
    }
}

const fn me_read(text: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: true,
        sender: "",
        body: Body::Text(text),
        status: MessageStatus::Read,
    }
}

/// T-29: an optimistic send still waiting for its ack.
const fn me_sending(text: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: true,
        sender: "",
        body: Body::Text(text),
        status: MessageStatus::Sending,
    }
}

/// T-29: a send the provider rejected; the row offers Retry.
const fn me_failed(text: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: true,
        sender: "",
        body: Body::Text(text),
        status: MessageStatus::Failed,
    }
}

const fn them_image(sender: &'static str, url: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::Image(url),
        status: MessageStatus::Read,
    }
}

const fn them_file(sender: &'static str, name: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::File(name),
        status: MessageStatus::Read,
    }
}

const fn them_image_caption(
    sender: &'static str,
    file_name: &'static str,
    caption: &'static str,
    width: u32,
    height: u32,
    top: [u8; 3],
    bottom: [u8; 3],
) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::ImageWithCaption {
            file_name,
            caption,
            width,
            height,
            top,
            bottom,
        },
        status: MessageStatus::Read,
    }
}

const fn them_album(
    sender: &'static str,
    file_name: &'static str,
    caption: Option<&'static str>,
    width: u32,
    height: u32,
    top: [u8; 3],
    bottom: [u8; 3],
) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::AlbumItem {
            file_name,
            caption,
            width,
            height,
            top,
            bottom,
        },
        status: MessageStatus::Read,
    }
}

const fn them_sticker(sender: &'static str) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::Sticker,
        status: MessageStatus::Read,
    }
}

const fn them_video(
    sender: &'static str,
    file_name: &'static str,
    duration_ms: u64,
    size_bytes: u64,
) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::Video {
            file_name,
            duration_ms,
            size_bytes,
        },
        status: MessageStatus::Read,
    }
}

const fn them_voice(sender: &'static str, duration_ms: u64, size_bytes: u64) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::Voice {
            duration_ms,
            size_bytes,
        },
        status: MessageStatus::Read,
    }
}

const fn them_file_meta(sender: &'static str, name: &'static str, size_bytes: u64) -> DemoMsg {
    DemoMsg {
        from_me: false,
        sender,
        body: Body::FileWithMeta { name, size_bytes },
        status: MessageStatus::Read,
    }
}

static ROOMS: &[DemoRoom] = &[
    // ------------------------------------------------------------------ Telegram
    DemoRoom {
        platform: Platform::Telegram,
        id: "tg-team",
        name: "Team Standup",
        msgs: &[
            them("Mara", "Morning all - standup in 10? I'll start the call."),
            them("Jules", "On my way, coffee first ☕"),
            me_read("I'll walk through the native sync prototype."),
            them(
                "Mara",
                "Reminder: the release checklist is in the pinned message. Two things left, the Windows installer and the macOS signing.",
            ),
            them_file("Mara", "release-checklist.md"),
            them(
                "Ravi",
                "Windows installer is green on my machine, I'll upload the artifact after this call.",
            ),
            me("Perfect. macOS signing is next on my list."),
            them("Mara", "Great, see you in a minute."),
            them(
                "Mara",
                "Heads up before the call: the full release checklist with every artifact link now lives at https://internal.example.com/chatmux/releases/2026-12-06/windows-installer-and-macos-signing/checklist.md so nobody has to dig through the pinned thread again.",
            ),
            // T-31: inline image + caption, 3-image album, unbubbled sticker,
            // video poster, voice note, and file card (all bundled/generated).
            them_image_caption(
                "Mara",
                "dashboard-preview.png",
                "Release status dashboard — ready for sign-off.",
                800,
                300,
                [46, 118, 210],
                [18, 42, 88],
            ),
            them_album(
                "Iris",
                "variant-dark.png",
                None,
                400,
                280,
                [124, 58, 237],
                [30, 27, 75],
            ),
            them_album(
                "Iris",
                "variant-teal.png",
                None,
                400,
                280,
                [13, 148, 136],
                [17, 94, 89],
            ),
            them_album(
                "Iris",
                "variant-amber.png",
                Some("Three theme variants for the release cards."),
                400,
                280,
                [217, 119, 6],
                [120, 53, 15],
            ),
            them_sticker("Jules"),
            them_video("Ravi", "installer-demo.mp4", 24_000, 4_200_000),
            them_voice("Mara", 18_000, 42_500),
            them_file_meta("Mara", "release-checklist.pdf", 28_400),
            // T-29 + Item 21: the send pipeline's two unsettled states close the
            // room — a Sending row and a Failed row with Retry — so the Fold
            // history's stick-bottom renders them on screen at every viewport.
            me_sending("Uploading the signed artifact now - 40 MB, bear with me."),
            me_failed("Push failed: the release branch moved. Retry when ready."),
        ],
    },
    DemoRoom {
        platform: Platform::Telegram,
        id: "tg-rust",
        name: "Rustacean Lounge",
        msgs: &[
            them(
                "Sven",
                "Borrow checker finally happy with the window state machine.",
            ),
            me_read("No Arc<Mutex> in sight."),
            them(
                "Ada",
                "Next step is the reducer, everything through one entry point.",
            ),
            them(
                "Ada",
                "Took me a while but the typestate token is worth it.",
            ),
            me("Now the paging edge cases. History never counts as unread."),
        ],
    },
    DemoRoom {
        platform: Platform::Telegram,
        id: "tg-mom",
        name: "Mom",
        msgs: &[
            them("Mom", "Did you eat something proper today? 🍲"),
            me_read("Yes, made pasta with the sauce you gave me."),
            them(
                "Mom",
                "Good. Call me when you have a minute, nothing urgent.",
            ),
        ],
    },
    DemoRoom {
        platform: Platform::Telegram,
        id: "tg-trip",
        name: "Iceland Trip 🏔",
        msgs: &[
            them(
                "Nina",
                "Flights booked! 14-21 March, Reykjavik in, Akureyri out.",
            ),
            them("Tomas", "Who is driving? I can rent the 4x4 under my name."),
            me_read("I'll split the rental with you."),
            them(
                "Nina",
                "Sending the route as a PDF, it has the huts and the fuel stops.",
            ),
            them_file("Nina", "iceland-route.pdf"),
            them(
                "Tomas",
                "That second hut has no signal, download the maps offline 🌋",
            ),
        ],
    },
    DemoRoom {
        platform: Platform::Telegram,
        id: "tg-design",
        name: "Design Crew",
        msgs: &[
            them(
                "Iris",
                "New sidebar mock is up, the status labels replace the dots.",
            ),
            them_image("Iris", "https://cdn.example.com/sidebar-status.png"),
            me("Love it. One label per platform, no guessing."),
            them("Iris", "Exactly. If it's syncing, it says the percentage."),
        ],
    },
    DemoRoom {
        platform: Platform::Telegram,
        id: "tg-alerts",
        name: "Deploy Alerts",
        msgs: &[
            them(
                "Deploy Bot",
                "release-2026.12.05 deployed to production at 21:14 UTC.",
            ),
            them("Deploy Bot", "gate-linux passed in 8m 12s."),
            them("Deploy Bot", "gate-windows passed in 11m 03s."),
        ],
    },
    // ------------------------------------------------------------------ WhatsApp
    DemoRoom {
        platform: Platform::WhatsApp,
        id: "wa-family",
        name: "Family",
        msgs: &[
            them("Dad", "Dinner at 7? Your aunt is coming over."),
            me_read("I'll bring dessert."),
            them("Sister", "I can do the salad 🥗"),
            them("Dad", "Great, see you both then."),
        ],
    },
    DemoRoom {
        platform: Platform::WhatsApp,
        id: "wa-plans",
        name: "Weekend Plans",
        msgs: &[
            them("Owen", "Trail starts at 8, bring water."),
            them("Priya", "Forecast says light rain, take a shell."),
            me("I'll be there. Car park or the station?"),
            them("Owen", "Car park, the north entrance."),
        ],
    },
    DemoRoom {
        platform: Platform::WhatsApp,
        id: "wa-football",
        name: "Sunday Football ⚽",
        msgs: &[
            them("Coach Ben", "We are one short for Sunday, anyone free?"),
            me_read("I can play, count me in."),
            them("Luca", "Same, I'll bring the bibs."),
            them("Coach Ben", "Perfect, 10am at the usual pitch."),
            them_file("Coach Ben", "team-sheet-week12.pdf"),
        ],
    },
    DemoRoom {
        platform: Platform::WhatsApp,
        id: "wa-bookclub",
        name: "Book Club",
        msgs: &[
            them("Hana", "Chapter 12 broke me. That last paragraph."),
            them("Marco", "I had to put it down for a minute, honestly."),
            me("Same here. The ending earns it though."),
            them("Hana", "Next meeting is at mine, Thursday 7:30."),
        ],
    },
    DemoRoom {
        platform: Platform::WhatsApp,
        id: "wa-neighbours",
        name: "Maple Street",
        msgs: &[
            them(
                "Mrs. Patel",
                "Does anyone know why the bins were not collected?",
            ),
            them("Tom", "Council says tomorrow, there was a driver shortage."),
            me("Thanks for checking Tom."),
        ],
    },
    DemoRoom {
        platform: Platform::WhatsApp,
        id: "wa-work",
        name: "Work Friends",
        msgs: &[
            them("Elena", "Lunch at the place across the road? The new one."),
            them(
                "Sam",
                "Yes please, I need out of this building for an hour.",
            ),
            me("Meet in the lobby at 12:30."),
            them(
                "Elena",
                "Bringing the intern too, she has not seen the good sandwich place yet.",
            ),
        ],
    },
    // ----------------------------------------------------------------- Instagram
    DemoRoom {
        platform: Platform::Instagram,
        id: "ig-ana",
        name: "Ana",
        msgs: &[
            them("Ana", "That UI screenshot looks clean."),
            me_read("Thanks! Native GPU, no WebView."),
            them(
                "Ana",
                "Sending you the photo from the shoot, pick whichever you like.",
            ),
            them_image("Ana", "https://cdn.example.com/ana-shoot-04.jpg"),
        ],
    },
    DemoRoom {
        platform: Platform::Instagram,
        id: "ig-leo",
        name: "Leo",
        msgs: &[
            them(
                "Leo",
                "Are you coming on Saturday? It's at the place by the river.",
            ),
            me("Wouldn't miss it. What time?"),
            them("Leo", "8ish, bring something to share 🎉"),
        ],
    },
    DemoRoom {
        platform: Platform::Instagram,
        id: "ig-studio",
        name: "Nova Studio",
        msgs: &[
            them("Nova", "New drop is live, the reels are doing well."),
            them_image("Nova", "https://cdn.example.com/nova-drop-12.jpg"),
            me("The second frame is the one."),
            them("Nova", "Agreed, we are using it for the banner."),
        ],
    },
    DemoRoom {
        platform: Platform::Instagram,
        id: "ig-climbing",
        name: "Climbing Crew",
        msgs: &[
            them(
                "Kit",
                "Indoor session tonight, the new bouldering wall is open.",
            ),
            me_read("I'm in, need to shake off the week."),
            them("Kit", "Meet at 6:30 by the lockers."),
        ],
    },
    DemoRoom {
        platform: Platform::Instagram,
        id: "ig-coffee",
        name: "Coffee Club",
        msgs: &[
            them(
                "Rosa",
                "Tried the new Ethiopian bean, it is all citrus and honey.",
            ),
            them("Dev", "Save me a cup, I'll swing by after work."),
            me("Putting the kettle on now ☕"),
        ],
    },
    DemoRoom {
        platform: Platform::Instagram,
        id: "ig-tattoo",
        name: "Tattoo Ideas",
        msgs: &[
            them(
                "Mila",
                "Found the artist I told you about, she has a waitlist.",
            ),
            them_image("Mila", "https://cdn.example.com/tattoo-flash-set.jpg"),
            me("The fine line one in the corner is perfect."),
            them("Mila", "Booked you a consult for next month."),
        ],
    },
    // ---------------------------------------------------------------- Messenger
    DemoRoom {
        platform: Platform::Messenger,
        id: "msg-jordan",
        name: "Jordan",
        msgs: &[
            them(
                "Jordan",
                "Did the native build finish? The old one keeps freezing on launch.",
            ),
            me_read("Green gate, no WebView."),
            them("Jordan", "Send it over, I'll test on the old laptop."),
        ],
    },
    DemoRoom {
        platform: Platform::Messenger,
        id: "msg-dnd",
        name: "D&D Night",
        msgs: &[
            them(
                "Alex",
                "Session moved to Thursday, the babysitter cancelled.",
            ),
            them("Bea", "Works for me. I'll bring snacks."),
            me("Thursday is good. Someone remind the bard about the cursed lute."),
            them("Alex", "He remembers. That is the problem 🎲"),
        ],
    },
    DemoRoom {
        platform: Platform::Messenger,
        id: "msg-landlord",
        name: "Landlord",
        msgs: &[
            them("Mr. Hale", "The plumber is coming Monday between 9 and 11."),
            me("I'll be home, thanks for arranging it."),
            them(
                "Mr. Hale",
                "Please leave the key with the neighbour if you get called in.",
            ),
        ],
    },
    DemoRoom {
        platform: Platform::Messenger,
        id: "msg-gym",
        name: "Gym Buddies",
        msgs: &[
            them("Ola", "Leg day, 7am, no excuses."),
            me_read("I'll be there. Barely."),
            them("Ola", "That's the spirit 💪"),
        ],
    },
    DemoRoom {
        platform: Platform::Messenger,
        id: "msg-music",
        name: "Music Swap",
        msgs: &[
            them(
                "Theo",
                "This album is exactly your thing, the bass lines are huge.",
            ),
            them_file("Theo", "late-night-drive.txt"),
            me("Halfway through, you were right."),
        ],
    },
    DemoRoom {
        platform: Platform::Messenger,
        id: "msg-hostel",
        name: "Hostel Friends",
        msgs: &[
            them(
                "Ines",
                "Anyone still in town next week? I have a spare bed.",
            ),
            me("I leave on Sunday, but thanks!"),
            them("Ines", "Next time then. Safe travels ✈️"),
        ],
    },
    // --------------------------------------------------------------------- Slack
    DemoRoom {
        platform: Platform::Slack,
        id: "sl-general",
        name: "#general",
        msgs: &[
            them("Priya", "Build is green on main."),
            them("Tom", "Store smoke passed too."),
            me("Shipping the sidebar status labels this afternoon."),
            them("Priya", "Nice, the colored dots were impossible to read."),
        ],
    },
    DemoRoom {
        platform: Platform::Slack,
        id: "sl-incidents",
        name: "#incidents",
        msgs: &[
            them("Oncall", "Nothing on fire. Yet."),
            them(
                "Oncall",
                "Resolved: relay timeouts on the EU region, 14 minutes of errors.",
            ),
        ],
    },
    DemoRoom {
        platform: Platform::Slack,
        id: "sl-design",
        name: "#design",
        msgs: &[
            them(
                "Iris",
                "Status label spec is in the doc, one line per platform.",
            ),
            them_image("Iris", "https://cdn.example.com/status-labels.png"),
            me("Approved, let's keep it to five states."),
        ],
    },
    DemoRoom {
        platform: Platform::Slack,
        id: "sl-backend",
        name: "#backend",
        msgs: &[
            them(
                "Ravi",
                "Sync progress now reports a total, so the UI can show a real percentage.",
            ),
            them(
                "Elena",
                "Does it regress if the provider resends an older phase?",
            ),
            them(
                "Ravi",
                "No, the reducer clamps it, that is one of the proven laws.",
            ),
            me("Tests cover the clamp, ship it."),
        ],
    },
    DemoRoom {
        platform: Platform::Slack,
        id: "sl-random",
        name: "#random",
        msgs: &[
            them("Sam", "The office plant has a name now. It is Gerald."),
            them("Elena", "Gerald is thriving."),
            me("Gerald outlasted two monitors."),
        ],
    },
    DemoRoom {
        platform: Platform::Slack,
        id: "sl-release",
        name: "#release",
        msgs: &[
            them("Release Bot", "Tag v0.9.0 created, artifacts queued."),
            them(
                "Release Bot",
                "Windows installer signed, macOS notarisation in progress.",
            ),
            them("Release Bot", "All artifacts published."),
        ],
    },
];

/// Demo rooms shown with a mute glyph. UI decoration only: no message routing,
/// notifications or unread behaviour depends on it.
pub(crate) fn muted_rooms() -> BTreeSet<(Platform, RoomId)> {
    ["wa-neighbours", "msg-gym", "sl-random"]
        .into_iter()
        .filter_map(|id| {
            ROOMS
                .iter()
                .find(|room| room.id == id)
                .map(|room| (room.platform, RoomId::new(room.id)))
        })
        .collect()
}

/// Demo rooms pinned to the top of the unified inbox, across platforms.
pub(crate) fn pinned_rooms() -> BTreeSet<(Platform, RoomId)> {
    ["tg-team", "wa-family", "sl-release"]
        .into_iter()
        .filter_map(|id| {
            ROOMS
                .iter()
                .find(|room| room.id == id)
                .map(|room| (room.platform, RoomId::new(room.id)))
        })
        .collect()
}

/// The whole demo state: rooms, multi-day history, unread counts, and one
/// platform per status so a screenshot shows every state. Auth events arrive
/// before their sync report, because a sync is accepted only while connected.
pub(crate) fn seed_state(now: i64) -> AppState {
    let mut app = AppState::default();
    let muted_rooms = muted_rooms();
    let span = (ROOMS.len() as i64)
        .saturating_sub(1)
        .saturating_mul(6)
        .saturating_mul(HOUR_MS);
    let base = now.saturating_sub(span).saturating_sub(HOUR_MS);
    for (room_index, room) in ROOMS.iter().enumerate() {
        app.reduce(ProviderEvent::RoomUpserted {
            room: Room {
                id: RoomId::new(room.id),
                platform: room.platform,
                name: room.name.to_owned(),
            },
        });
        let mut last_timestamp = None;
        let mut album_base_ts: Option<i64> = None;
        let mut album_step: i64 = 0;
        for (msg_index, msg) in room.msgs.iter().enumerate() {
            // tg-team spans yesterday and today (date separators) with a tight
            // same-sender pair (grouping) and ends on its two unsettled sends
            // (the media previews sit above them, T-31).
            let timestamp = if matches!(msg.body, Body::AlbumItem { .. }) {
                let base_ts = *album_base_ts.get_or_insert_with(|| {
                    now.saturating_sub((90 - (msg_index as i64) * 4).saturating_mul(MINUTE_MS))
                });
                album_step += 1;
                base_ts.saturating_add(album_step.saturating_mul(400))
            } else {
                album_base_ts = None;
                album_step = 0;
                if room.id == "tg-team" {
                    let day: i64 = if msg_index < 4 { 1 } else { 0 };
                    now.saturating_sub(day.saturating_mul(DAY_MS))
                        .saturating_sub((90 - (msg_index as i64) * 4).saturating_mul(MINUTE_MS))
                } else {
                    let room_offset =
                        (ROOMS.len().saturating_sub(1) as i64 - room_index as i64) * 6 * HOUR_MS;
                    base.saturating_add(room_offset)
                        .saturating_add((msg_index as i64) * 7 * MINUTE_MS)
                }
            };
            let id = MessageId::new(format!("demo-{}-{msg_index}", room.id));
            let (content, media_ref) = match &msg.body {
                Body::Text(text) => (MessageContent::Text((*text).to_owned()), None),
                Body::Image(url) => (
                    MessageContent::Image {
                        url: (*url).to_owned(),
                    },
                    None,
                ),
                Body::File(name) => (
                    MessageContent::File {
                        name: (*name).to_owned(),
                        size: 0,
                        path: None,
                    },
                    None,
                ),
                Body::ImageWithCaption {
                    file_name,
                    caption,
                    width,
                    height,
                    ..
                } => (
                    MessageContent::Text((*caption).to_owned()),
                    Some(MediaRef {
                        platform: room.platform,
                        room_id: RoomId::new(room.id),
                        message_id: id.clone(),
                        kind: MediaKind::Image,
                        mime: Some(String::from("image/bmp")),
                        size_bytes: Some(184_320),
                        width: Some(*width),
                        height: Some(*height),
                        duration_ms: None,
                        file_name: Some((*file_name).to_owned()),
                        thumbnail: None,
                        source: MediaSource::Handle {
                            locator: format!("demo:{}", id.as_str()),
                        },
                    }),
                ),
                Body::AlbumItem {
                    file_name,
                    caption,
                    width,
                    height,
                    ..
                } => (
                    match caption {
                        Some(text) => MessageContent::Text((*text).to_owned()),
                        None => MessageContent::Unsupported,
                    },
                    Some(MediaRef {
                        platform: room.platform,
                        room_id: RoomId::new(room.id),
                        message_id: id.clone(),
                        kind: MediaKind::Image,
                        mime: Some(String::from("image/bmp")),
                        size_bytes: Some(128_000),
                        width: Some(*width),
                        height: Some(*height),
                        duration_ms: None,
                        file_name: Some((*file_name).to_owned()),
                        thumbnail: None,
                        source: MediaSource::Handle {
                            locator: format!("demo:{}", id.as_str()),
                        },
                    }),
                ),
                Body::Sticker => (
                    MessageContent::Unsupported,
                    Some(MediaRef {
                        platform: room.platform,
                        room_id: RoomId::new(room.id),
                        message_id: id.clone(),
                        kind: MediaKind::Sticker,
                        mime: Some(String::from("image/png")),
                        size_bytes: Some(42_000),
                        width: Some(92),
                        height: Some(92),
                        duration_ms: None,
                        file_name: Some(String::from("sticker.png")),
                        thumbnail: None,
                        source: MediaSource::Handle {
                            locator: format!("demo:{}", id.as_str()),
                        },
                    }),
                ),
                Body::Video {
                    file_name,
                    duration_ms,
                    size_bytes,
                } => (
                    MessageContent::Unsupported,
                    Some(MediaRef {
                        platform: room.platform,
                        room_id: RoomId::new(room.id),
                        message_id: id.clone(),
                        kind: MediaKind::Video,
                        mime: Some(String::from("video/mp4")),
                        size_bytes: Some(*size_bytes),
                        width: Some(640),
                        height: Some(260),
                        duration_ms: Some(*duration_ms),
                        file_name: Some((*file_name).to_owned()),
                        thumbnail: Some(generate_gradient_bmp(
                            320,
                            130,
                            [30, 41, 59],
                            [15, 23, 42],
                        )),
                        source: MediaSource::Handle {
                            locator: format!("demo:{}", id.as_str()),
                        },
                    }),
                ),
                Body::Voice {
                    duration_ms,
                    size_bytes,
                } => (
                    MessageContent::Unsupported,
                    Some(MediaRef {
                        platform: room.platform,
                        room_id: RoomId::new(room.id),
                        message_id: id.clone(),
                        kind: MediaKind::Voice,
                        mime: Some(String::from("audio/ogg")),
                        size_bytes: Some(*size_bytes),
                        width: None,
                        height: None,
                        duration_ms: Some(*duration_ms),
                        file_name: Some(String::from("voice-note.ogg")),
                        thumbnail: None,
                        source: MediaSource::Handle {
                            locator: format!("demo:{}", id.as_str()),
                        },
                    }),
                ),
                Body::FileWithMeta { name, size_bytes } => (
                    MessageContent::File {
                        name: (*name).to_owned(),
                        size: *size_bytes,
                        path: None,
                    },
                    Some(MediaRef {
                        platform: room.platform,
                        room_id: RoomId::new(room.id),
                        message_id: id.clone(),
                        kind: MediaKind::File,
                        mime: Some(String::from("application/pdf")),
                        size_bytes: Some(*size_bytes),
                        width: None,
                        height: None,
                        duration_ms: None,
                        file_name: Some((*name).to_owned()),
                        thumbnail: None,
                        source: MediaSource::Handle {
                            locator: format!("demo:{}", id.as_str()),
                        },
                    }),
                ),
            };
            let mut message = UnifiedMessage::new(
                room.platform,
                RoomId::new(room.id),
                id.clone(),
                timestamp,
                msg.from_me,
                content,
            );
            message.set_media(media_ref);
            last_timestamp = Some(timestamp);
            if !msg.from_me {
                message.set_sender_name(Some(msg.sender.to_owned()));
            }
            app.reduce(ProviderEvent::MessageReceived { message });
            if msg.from_me {
                app.reduce(ProviderEvent::MessageStatusUpdated {
                    platform: room.platform,
                    room_id: RoomId::new(room.id),
                    message_id: id,
                    status: msg.status,
                });
            }
        }
        // The demo read position is just after my last own message, so unread is
        // exactly the incoming messages after it. A room ending in my message is
        // therefore always read: own sends never add unread (L3).
        let unread = room
            .msgs
            .iter()
            .rev()
            .take_while(|msg| !msg.from_me)
            .count() as u32;
        app.reduce(ProviderEvent::DialogUpserted {
            platform: room.platform,
            room_id: RoomId::new(room.id),
            unread,
            pinned: false,
            archived: false,
            mute_until: muted_rooms
                .contains(&(room.platform, RoomId::new(room.id)))
                .then_some(i64::MAX),
            peer_kind: PeerKind::Group,
            last_preview: None,
            last_timestamp,
        });
    }
    for (platform, state) in [
        (Platform::Telegram, AuthState::Connected),
        (Platform::WhatsApp, AuthState::Connected),
        (Platform::Slack, AuthState::Connected),
        (Platform::Instagram, AuthState::Connected),
        (Platform::Messenger, AuthState::Disconnected),
    ] {
        app.reduce(ProviderEvent::AuthChanged {
            platform,
            state,
            detail: None,
            flow_id: None,
        });
    }
    for (platform, phase, done, total) in [
        (Platform::Telegram, SyncPhase::Syncing, 12, Some(50)),
        (Platform::WhatsApp, SyncPhase::UpToDate, 100, Some(100)),
        (Platform::Slack, SyncPhase::Connecting, 0, None),
        (Platform::Instagram, SyncPhase::Error, 3, Some(10)),
    ] {
        app.reduce(ProviderEvent::SyncProgress {
            platform,
            phase,
            done,
            total,
        });
    }
    app
}

/// Pre-populates `MediaUiState` with generated BMP bytes for every demo media
/// item so headless screenshots draw real images without touching the network.
pub(crate) fn demo_media_ui() -> MediaUiState {
    let mut ui = MediaUiState::default();
    let checklist_path = std::env::temp_dir().join("chatmux-demo-checklist.pdf");
    let _ = std::fs::write(&checklist_path, b"%PDF-1.4\n% ChatMux demo checklist\n");
    for room in ROOMS {
        for (msg_index, msg) in room.msgs.iter().enumerate() {
            let id = MessageId::new(format!("demo-{}-{msg_index}", room.id));
            let key = MediaKey::new(room.platform, &id, MediaVariant::Full);
            match &msg.body {
                Body::ImageWithCaption {
                    width,
                    height,
                    top,
                    bottom,
                    ..
                } => {
                    ui.demo_bytes
                        .insert(key, generate_gradient_bmp(*width, *height, *top, *bottom));
                }
                Body::AlbumItem {
                    width,
                    height,
                    top,
                    bottom,
                    ..
                } => {
                    ui.demo_bytes
                        .insert(key, generate_gradient_bmp(*width / 2, *height / 2, *top, *bottom));
                }
                Body::Sticker => {
                    ui.demo_bytes.insert(key, generate_sticker_bmp(112));
                }
                Body::FileWithMeta { size_bytes, .. } => {
                    ui.transfers.insert(
                        key,
                        MediaTransfer {
                            state: DownloadState::Ready,
                            done: *size_bytes,
                            total: *size_bytes,
                            path: Some(checklist_path.clone()),
                            error: None,
                        },
                    );
                }
                Body::Image(_) => {
                    ui.demo_bytes.insert(
                        key,
                        generate_gradient_bmp(160, 100, [56, 189, 248], [30, 58, 138]),
                    );
                }
                Body::Text(_) | Body::File(_) | Body::Video { .. } | Body::Voice { .. } => {}
            }
        }
    }
    ui
}
