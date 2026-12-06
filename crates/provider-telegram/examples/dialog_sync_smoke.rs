//! Offline smoke for T-25: a fake dialog source drives the pure snapshot ->
//! events mapping, the server-unread reducer law, and sync progress. No
//! network, no session.

use chat_core::{
    AppState, AuthState, PeerKind, Platform, ProviderEvent, RoomId, SyncPhase, next_unread_row,
    server_unread, sync_complete, sync_done, sync_phase_for,
};
use provider_telegram::{DialogSnapshot, dialog_events, display_name};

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

    // The server count replaces local state and is idempotent on replay. A
    // history row (not a new SQLite row) never bumps it.
    assert_eq!(server_unread(2, 99), 2);
    app.reduce(ProviderEvent::DialogUpserted {
        platform: Platform::Telegram,
        room_id: ada.clone(),
        unread: 2,
        pinned: true,
        archived: false,
        peer_kind: PeerKind::User,
        last_preview: None,
        last_timestamp: None,
    });
    assert_eq!(app.unread_count(Platform::Telegram, &ada), 2);
    assert_eq!(next_unread_row(2, false, false), 2);
    assert_eq!(next_unread_row(2, false, true), 3);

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
    assert_eq!(complete.map(|state| state.phase()), Some(SyncPhase::UpToDate));
    assert_eq!(complete.map(|state| state.done()), Some(2));

    // UpToDate never regresses to Syncing (law sync_up_to_date_terminal).
    app.reduce(ProviderEvent::SyncProgress {
        platform: Platform::Telegram,
        phase: SyncPhase::Syncing,
        done: 9,
        total: Some(10),
    });
    let terminal = app.sync_state(Platform::Telegram);
    assert_eq!(terminal.map(|state| state.phase()), Some(SyncPhase::UpToDate));

    println!("dialog_sync_smoke OK");
}
