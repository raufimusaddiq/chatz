//! Offline smoke for T-25: a fake dialog source drives the pure snapshot ->
//! events mapping, the server-unread reducer law, and sync progress. No
//! network, no session.

use chat_core::{
    AppAction, AppState, AuthState, MessageContent, MessageId, PeerKind, Platform, ProviderEvent,
    RoomId, SyncPhase, UnifiedMessage, advance_snapshot_watermark, compact_badge_label,
    next_unread_row, row_badge_label, snapshot_unread, snapshot_watermark_accepts, sync_complete,
    sync_done, sync_phase_for, unread_total_visible,
};
use provider_telegram::{DialogSnapshot, dialog_events, display_name};

fn live(room: &RoomId, id: &str, ts: i64) -> UnifiedMessage {
    UnifiedMessage::new(
        Platform::Telegram,
        room.clone(),
        MessageId::new(id),
        ts,
        false,
        MessageContent::Text(format!("live {ts}")),
    )
}

fn main() {
    // Names come from first/last (or title), never a numeric id.
    assert_eq!(
        display_name(Some("Ada"), Some("Lovelace")),
        Some(String::from("Ada Lovelace"))
    );
    assert_eq!(display_name(Some("Ada"), None), Some(String::from("Ada")));
    assert_eq!(display_name(None, None), None);

    // Fake dialog source: two dialogs with server unread, flags and a preview.
    let fake = vec![
        DialogSnapshot {
            room_id: String::from("1001"),
            title: String::from("Ada Lovelace"),
            peer_kind: PeerKind::User,
            unread: 2,
            pinned: true,
            archived: false,
            mute_until: None,
            preview: Some(String::from("hello")),
            last_timestamp: Some(10),
        },
        DialogSnapshot {
            room_id: String::from("-2002"),
            title: String::from("Rustacean Lounge"),
            peer_kind: PeerKind::Group,
            unread: 5,
            pinned: false,
            archived: true,
            mute_until: None,
            preview: Some(String::from("Grace: PR is up")),
            last_timestamp: Some(20),
        },
    ];

    let mut app = AppState::default();
    let mut rooms = 0_u32;
    let mut dialogs = 0_u32;
    for snapshot in fake {
        let expected_title = snapshot.title.clone();
        let expected_kind = snapshot.peer_kind;
        let expected_unread = snapshot.unread;
        for event in dialog_events(snapshot) {
            if let ProviderEvent::RoomUpserted { room } = &event {
                rooms = rooms.saturating_add(1);
                assert_eq!(room.platform, Platform::Telegram);
                assert_eq!(room.name, expected_title);
                assert!(
                    !room.name.chars().all(|c| c.is_ascii_digit()),
                    "room name fell back to a raw id"
                );
            }
            if let ProviderEvent::DialogUpserted {
                unread, peer_kind, ..
            } = &event
            {
                dialogs = dialogs.saturating_add(1);
                assert_eq!(*unread, expected_unread);
                assert_eq!(*peer_kind, expected_kind);
            }
            app.reduce(event);
        }
    }
    assert_eq!(rooms, 2);
    assert_eq!(dialogs, 2);

    let ada = RoomId::new("1001");
    let group = RoomId::new("-2002");
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 2);
    assert_eq!(app.unread_count(Platform::Telegram, &group), 5);
    // T-34: the archived room keeps its row count but adds nothing to totals.
    assert_eq!(app.total_unread(0), 2);
    assert_eq!(app.platform_unread(Platform::Telegram, 0), 2);
    // T-34: a mute counts until its end, then the room counts again.
    assert_eq!(unread_total_visible(100, [(Some(200), false, 5)]), 0);
    assert_eq!(unread_total_visible(300, [(Some(200), false, 5)]), 5);
    // Badge text: rows cap at 999+, sidebar counts stay compact and capped.
    assert_eq!(row_badge_label(999), "999");
    assert_eq!(row_badge_label(1000), "999+");
    assert_eq!(compact_badge_label(999), "999");
    assert_eq!(compact_badge_label(1200), "1.2K");
    assert_eq!(compact_badge_label(12_000), "12K");
    assert_eq!(compact_badge_label(121_891), "99K+");
    assert_eq!(compact_badge_label(99_000), "99K+");

    // Folder 1 (Archive): the raw pass forces archived even when Telegram
    // omits folder_id; the main folder archives only on folder_id == 1.
    assert!(provider_telegram::dialog_archived(true, None));
    assert!(provider_telegram::dialog_archived(true, Some(0)));
    assert!(provider_telegram::dialog_archived(false, Some(1)));
    assert!(!provider_telegram::dialog_archived(false, None));
    assert!(!provider_telegram::dialog_archived(false, Some(0)));

    // Archive pager: only a full page with a cursor anchor continues; a short
    // page or a missing anchor ends the pass (no infinite loop).
    assert!(provider_telegram::archive_pager_continues(true, true));
    assert!(!provider_telegram::archive_pager_continues(false, true));
    assert!(!provider_telegram::archive_pager_continues(true, false));

    // An archived dialog maps into the core: the room row plus its archived
    // flag survive the reducer, the room keeps its own count but adds nothing
    // to totals (law unread_total_excludes_archived).
    let archived_id = RoomId::new("-3003");
    let mut archived_app = AppState::default();
    for event in dialog_events(DialogSnapshot {
        room_id: String::from("-3003"),
        title: String::from("Quiet Lounge"),
        peer_kind: PeerKind::Group,
        unread: 7,
        pinned: false,
        archived: true,
        mute_until: None,
        preview: None,
        last_timestamp: Some(30),
    }) {
        archived_app.reduce(event);
    }
    assert_eq!(
        archived_app
            .room(Platform::Telegram, &archived_id)
            .map(|room| room.is_archived()),
        Some(true)
    );
    assert_eq!(
        archived_app.unread_count(Platform::Telegram, &archived_id),
        7
    );
    assert_eq!(archived_app.total_unread(0), 0);

    // T-25 unread race: a snapshot stores the dialog's last-message watermark.
    // A live message at/behind it is already in the server count; a newer one
    // adds on top; an older snapshot never lowers the count.
    assert_eq!(snapshot_unread(2, 99, true), 2);
    assert_eq!(snapshot_unread(99, 3, false), 3);
    assert!(snapshot_watermark_accepts(100, Some(90)));
    assert!(!snapshot_watermark_accepts(80, Some(90)));
    assert_eq!(advance_snapshot_watermark(Some(100), 110), Some(110));
    assert_eq!(advance_snapshot_watermark(Some(120), 110), Some(120));
    assert!(!snapshot_watermark_accepts(105, Some(110)));

    // Snapshot N=2 with last-message ts=100.
    app.reduce(ProviderEvent::DialogUpserted {
        platform: Platform::Telegram,
        room_id: ada.clone(),
        unread: 2,
        pinned: true,
        archived: false,
        mute_until: None,
        peer_kind: PeerKind::User,
        last_preview: None,
        last_timestamp: Some(100),
    });
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 2);

    // A live message at ts=90 is behind the watermark: already counted.
    app.reduce(AppAction::MessageArrived {
        message: live(&ada, "live-90", 90),
        is_new_row: true,
    });
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 2);

    // A live message at ts=110 is newer than the watermark: adds one.
    app.reduce(AppAction::MessageArrived {
        message: live(&ada, "live-110", 110),
        is_new_row: true,
    });
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 3);

    // The counted live message raised the watermark to 110. A snapshot that is
    // newer than the last snapshot (105) but older than the live message does
    // not include it, so it is ignored instead of losing the +1.
    app.reduce(ProviderEvent::DialogUpserted {
        platform: Platform::Telegram,
        room_id: ada.clone(),
        unread: 2,
        pinned: true,
        archived: false,
        mute_until: None,
        peer_kind: PeerKind::User,
        last_preview: None,
        last_timestamp: Some(105),
    });
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 3);

    // An older replayed snapshot must not lower the count either.
    app.reduce(ProviderEvent::DialogUpserted {
        platform: Platform::Telegram,
        room_id: ada.clone(),
        unread: 99,
        pinned: true,
        archived: false,
        mute_until: None,
        peer_kind: PeerKind::User,
        last_preview: None,
        last_timestamp: Some(80),
    });
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 3);

    // A snapshot at ts=120 includes the 110 message and replaces correctly.
    app.reduce(ProviderEvent::DialogUpserted {
        platform: Platform::Telegram,
        room_id: ada.clone(),
        unread: 4,
        pinned: true,
        archived: false,
        mute_until: None,
        peer_kind: PeerKind::User,
        last_preview: None,
        last_timestamp: Some(120),
    });
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 4);

    // A history row (not a new SQLite row) never bumps it either.
    assert_eq!(next_unread_row(3, false, false), 3);
    assert_eq!(next_unread_row(3, false, true), 4);

    // Sync progress clamps done to the total; completion maps to UpToDate.
    assert_eq!(sync_done(999, Some(10)), 10);
    assert_eq!(sync_done(7, None), 7);
    assert!(sync_complete(10, Some(10)));
    assert!(!sync_complete(9, Some(10)));
    assert!(!sync_complete(0, None));
    assert_eq!(
        sync_phase_for(sync_complete(10, Some(10))),
        SyncPhase::UpToDate
    );
    assert_eq!(
        sync_phase_for(sync_complete(3, Some(10))),
        SyncPhase::Syncing
    );

    // T-24's law sync_progress_requires_connected: progress before a Connected
    // event is dropped, so a stale watchdog cannot mark a dead session synced.
    assert!(app.sync_state(Platform::Telegram).is_none());
    app.reduce(ProviderEvent::SyncProgress {
        platform: Platform::Telegram,
        phase: SyncPhase::Syncing,
        done: 1,
        total: Some(2),
    });
    assert!(app.sync_state(Platform::Telegram).is_none());

    app.reduce(ProviderEvent::AuthChanged {
        platform: Platform::Telegram,
        state: AuthState::Connected,
        detail: None,
        flow_id: None,
    });
    app.reduce(ProviderEvent::SyncProgress {
        platform: Platform::Telegram,
        phase: SyncPhase::Syncing,
        done: 1,
        total: Some(2),
    });
    let sync = app.sync_state(Platform::Telegram);
    assert_eq!(sync.map(|state| state.phase()), Some(SyncPhase::Syncing));
    assert_eq!(sync.map(|state| state.done()), Some(1));
    assert_eq!(sync.and_then(|state| state.total()), Some(2));

    app.reduce(ProviderEvent::SyncProgress {
        platform: Platform::Telegram,
        phase: SyncPhase::UpToDate,
        done: 2,
        total: Some(2),
    });
    let complete = app.sync_state(Platform::Telegram);
    assert_eq!(
        complete.map(|state| state.phase()),
        Some(SyncPhase::UpToDate)
    );
    assert_eq!(complete.map(|state| state.done()), Some(2));

    // UpToDate never regresses to Syncing (law sync_up_to_date_terminal).
    app.reduce(ProviderEvent::SyncProgress {
        platform: Platform::Telegram,
        phase: SyncPhase::Syncing,
        done: 9,
        total: Some(10),
    });
    let terminal = app.sync_state(Platform::Telegram);
    assert_eq!(
        terminal.map(|state| state.phase()),
        Some(SyncPhase::UpToDate)
    );

    // T-47: Telegram user/chat photo extraction + stripped_thumb expansion.
    let tg_user = RoomId::new("42");
    let user_photo = grammers_client::tl::enums::UserProfilePhoto::Photo(
        grammers_client::tl::types::UserProfilePhoto {
            has_video: false,
            personal: false,
            photo_id: 987_654_321,
            stripped_thumb: Some(vec![0x01, 4, 4, 0xaa, 0xbb]),
            dc_id: 2,
        },
    );
    let u_extracted = provider_telegram::media::avatar_from_user_photo(&tg_user, &user_photo);
    assert!(u_extracted.is_some());
    if let Some((u_av, u_thumb)) = u_extracted {
        assert_eq!(u_av.platform, Platform::Telegram);
        assert_eq!(u_av.version, "987654321");
        assert!(u_av.url.is_none());
        let expanded = u_thumb
            .as_deref()
            .and_then(provider_telegram::media::expand_stripped_thumb);
        assert!(expanded.is_some());
        if let Some(jpeg) = expanded {
            assert_eq!(chat_core::sniff_image_extension(&jpeg), Some("jpg"));
        }
    }
    assert!(
        provider_telegram::media::avatar_from_user_photo(
            &tg_user,
            &grammers_client::tl::enums::UserProfilePhoto::Empty,
        )
        .is_none()
    );
    let tg_chat = RoomId::new("9001");
    let chat_photo = grammers_client::tl::enums::ChatPhoto::Photo(
        grammers_client::tl::types::ChatPhoto {
            has_video: false,
            photo_id: 112_233,
            stripped_thumb: None,
            dc_id: 4,
        },
    );
    let c_extracted = provider_telegram::media::avatar_from_chat_photo(&tg_chat, &chat_photo);
    assert!(c_extracted.is_some());
    if let Some((c_av, _)) = c_extracted {
        assert_eq!(c_av.version, "112233");
    }
    assert!(
        provider_telegram::media::avatar_from_chat_photo(
            &tg_chat,
            &grammers_client::tl::enums::ChatPhoto::Empty,
        )
        .is_none()
    );
    assert!(provider_telegram::media::expand_stripped_thumb(&[0x02, 1, 1, 0]).is_none());

    println!("dialog_sync_smoke OK");
}
