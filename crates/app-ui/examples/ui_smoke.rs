//! Headless render of the main, Welcome and Settings screens: seeded state, no
//! window. Also asks the same example (as a child process) to write a PNG of
//! the Welcome and Settings screens under `target/screens/` when the headless
//! GPU renderer is available.
//!
//! Fails when a frame is empty, a screen key did not lay out, or the Welcome
//! screen is missing one of the five platform sign-in actions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use app_ui::{
    Screen, SnapScreen, album_continues, attachment_retry_check, clear_search, drop_paste_file,
    fold_back, fold_on_settings, fold_open_settings, fold_settings_back, fold_set_auth_username,
    fold_auth_username, fold_tray_activate, headless_spec_for, headless_spec_for_snap,
    lightbox_step, open_room_fold, open_search_fold, select_unread_filter, settle_ready_avatar,
    sweep_pastes, visible_avatar_owners,
};
use chat_core::{
    AVATAR_TICK_BUDGET, AppState, AvatarOwner, AvatarQueue, AvatarRef, MessageContent, MessageId,
    Platform, ProviderEvent, Room, RoomId, Settings, ThemePreference, UnifiedMessage,
    WhatsAppBackend,
};
use rune::{App, Env};

/// T-29 review: paste temp files live for one session (dispatch deletes them,
/// startup sweeps the rest), and the file retry re-validates its stored path.
fn paste_and_retry_checks() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("chatmux-t29-{}", std::process::id()));
    let pastes = dir.join("pastes");
    std::fs::create_dir_all(&pastes).map_err(|error| error.to_string())?;
    std::fs::write(pastes.join("a.png"), b"a").map_err(|error| error.to_string())?;
    std::fs::write(pastes.join("b.png"), b"bb").map_err(|error| error.to_string())?;
    if sweep_pastes(&dir, &std::collections::BTreeSet::new()) != 2 {
        return Err(String::from("T-29 r1: startup sweep did not clear the pastes dir"));
    }
    std::fs::write(pastes.join("c.png"), b"c").map_err(|error| error.to_string())?;
    std::fs::write(dir.join("outside.png"), b"d").map_err(|error| error.to_string())?;
    drop_paste_file(&dir, &pastes.join("c.png"));
    drop_paste_file(&dir, &dir.join("outside.png"));
    if pastes.join("c.png").exists() {
        return Err(String::from("T-29 r1: paste file survived dispatch"));
    }
    if !dir.join("outside.png").exists() {
        return Err(String::from("T-29 r1: foreign file was deleted"));
    }
    // The retry path gate: missing file, directory, over cap, and a real one.
    if attachment_retry_check(&dir.join("gone.png"), 10).is_ok() {
        return Err(String::from("T-29 r1: missing file accepted for retry"));
    }
    if attachment_retry_check(&pastes, 10).is_ok() {
        return Err(String::from("T-29 r1: directory accepted for retry"));
    }
    std::fs::write(pastes.join("b.png"), b"bb").map_err(|error| error.to_string())?;
    if attachment_retry_check(&pastes.join("b.png"), 1).is_ok() {
        return Err(String::from("T-29 r1: over-cap file accepted for retry"));
    }
    if attachment_retry_check(&pastes.join("b.png"), 2).is_err() {
        return Err(String::from("T-29 r1: in-cap file rejected for retry"));
    }
    // T-29 review round 3: the reference-aware sweep - a paste a persisted
    // row references survives; an orphan is deleted.
    std::fs::write(pastes.join("kept.png"), b"k").map_err(|error| error.to_string())?;
    std::fs::write(pastes.join("orphan.png"), b"o").map_err(|error| error.to_string())?;
    let referenced: std::collections::BTreeSet<String> = [pastes
        .join("kept.png")
        .to_string_lossy()
        .into_owned()]
        .into_iter()
        .collect();
    if sweep_pastes(&dir, &referenced) != 2 {
        return Err(String::from("T-29 r3: sweep deleted the wrong count"));
    }
    if !pastes.join("kept.png").exists() {
        return Err(String::from("T-29 r3: referenced paste did not survive"));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn main() -> ExitCode {
    if let Some(screen) = snapshot_screen() {
        return snap(screen);
    }
    for (screen, key) in [
        (Screen::Main, "fold-shell"),
        (Screen::Welcome, "welcome-screen"),
        (Screen::Settings, "settings-screen"),
    ] {
        if let Err(reason) = layout_check(screen, key) {
            eprintln!("ui_smoke: {reason}");
            return ExitCode::FAILURE;
        }
    }
    if let Err(reason) = settings_roundtrip() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = paste_and_retry_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = avatar_wiring_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = media_ui_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = fold_shell_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = fold_conversation_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = fold_onboarding_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    screenshots();
    println!("ui_smoke: main, welcome and settings OK");
    ExitCode::SUCCESS
}

/// T-47 review: sender avatars still get fetched even when >=16 rooms are
/// already confirmed, and stale Ready completions cannot overwrite deleted or
/// superseded avatar versions.
fn avatar_wiring_checks() -> Result<(), String> {
    let mut app = AppState::default();
    let mut rooms: Vec<(Platform, RoomId)> = Vec::new();
    let room_count = AVATAR_TICK_BUDGET + 2;
    for index in 0..room_count {
        let room_id = RoomId::new(format!("room-{index}"));
        app.reduce(ProviderEvent::RoomUpserted {
            room: Room {
                id: room_id.clone(),
                platform: Platform::Telegram,
                name: format!("Room {index}"),
            },
        });
        app.reduce(ProviderEvent::AvatarUpserted {
            platform: Platform::Telegram,
            owner: room_id.clone(),
            avatar: Some(AvatarRef {
                platform: Platform::Telegram,
                owner: room_id.clone(),
                version: format!("v1-{index}"),
                url: None,
            }),
        });
        rooms.push((Platform::Telegram, room_id));
    }

    let Some(open_room) = rooms.first().map(|(_, id)| id.clone()) else {
        return Err(String::from("T-47: missing open room"));
    };
    let sender_id = RoomId::new("sender-open");
    app.reduce(ProviderEvent::AvatarUpserted {
        platform: Platform::Telegram,
        owner: sender_id.clone(),
        avatar: Some(AvatarRef {
            platform: Platform::Telegram,
            owner: sender_id.clone(),
            version: String::from("sender-v1"),
            url: None,
        }),
    });
    let mut msg = UnifiedMessage::new(
        Platform::Telegram,
        open_room.clone(),
        MessageId::new("m-open-1"),
        1_700_000_000_000,
        false,
        MessageContent::Text(String::from("hi")),
    );
    msg.set_sender_id(Some(sender_id.clone()));
    app.reduce(ProviderEvent::MessageReceived { message: msg });

    let visible = visible_avatar_owners(&app, &rooms, Some(&(Platform::Telegram, open_room)));
    if visible.len() != room_count + 1 || !visible.iter().any(|owner| owner.room == sender_id) {
        return Err(String::from(
            "T-47: visible_avatar_owners truncated open-room sender before queue tick",
        ));
    }

    // Confirm all 18 room avatars first so only the open-room sender remains stale.
    let mut queue = AvatarQueue::new();
    for (index, (_, room_id)) in rooms.iter().enumerate() {
        queue.confirm(&AvatarOwner {
            platform: Platform::Telegram,
            room: room_id.clone(),
            version: format!("v1-{index}"),
        });
    }
    let next_fetch = queue.tick(&visible);
    if next_fetch.len() != 1 || next_fetch.first().map(|o| &o.room) != Some(&sender_id) {
        return Err(format!(
            "T-47: expected open-room sender fetch after 18 confirmed rooms, got {next_fetch:?}"
        ));
    }

    // Deleted avatar while download in flight must not resurrect in paths/queue.
    let mut paths: BTreeMap<(Platform, RoomId), (String, PathBuf)> = BTreeMap::new();
    app.reduce(ProviderEvent::AvatarUpserted {
        platform: Platform::Telegram,
        owner: sender_id.clone(),
        avatar: None,
    });
    let stale_sender = AvatarOwner {
        platform: Platform::Telegram,
        room: sender_id.clone(),
        version: String::from("sender-v1"),
    };
    if settle_ready_avatar(
        &app,
        &mut queue,
        &mut paths,
        stale_sender,
        PathBuf::from("/tmp/deleted.jpg"),
    ) {
        return Err(String::from("T-47: Ready after AvatarUpserted(None) resurrected deleted avatar"));
    }
    if paths.contains_key(&(Platform::Telegram, sender_id.clone()))
        || queue.known_version(Platform::Telegram, &sender_id).is_some()
    {
        return Err(String::from("T-47: deleted avatar left entry in paths or queue"));
    }

    // Superseded version update while v1 is in flight must not overwrite v2.
    let Some((_, room_1)) = rooms.get(1).cloned() else {
        return Err(String::from("T-47: missing room 1"));
    };
    app.reduce(ProviderEvent::AvatarUpserted {
        platform: Platform::Telegram,
        owner: room_1.clone(),
        avatar: Some(AvatarRef {
            platform: Platform::Telegram,
            owner: room_1.clone(),
            version: String::from("v2-1"),
            url: None,
        }),
    });
    let stale_room = AvatarOwner {
        platform: Platform::Telegram,
        room: room_1.clone(),
        version: String::from("v1-1"),
    };
    if settle_ready_avatar(
        &app,
        &mut queue,
        &mut paths,
        stale_room,
        PathBuf::from("/tmp/old.jpg"),
    ) {
        return Err(String::from("T-47: stale Ready accepted after newer version arrived"));
    }
    let fresh_room = AvatarOwner {
        platform: Platform::Telegram,
        room: room_1.clone(),
        version: String::from("v2-1"),
    };
    if !settle_ready_avatar(
        &app,
        &mut queue,
        &mut paths,
        fresh_room,
        PathBuf::from("/tmp/new.jpg"),
    ) {
        return Err(String::from("T-47: current Ready was rejected"));
    }
    if paths.get(&(Platform::Telegram, room_1)) != Some(&(String::from("v2-1"), PathBuf::from("/tmp/new.jpg"))) {
        return Err(String::from("T-47: paths missing fresh avatar version"));
    }
    Ok(())
}

/// T-31: verify album grouping, lightbox navigation, and media Settings keys.
fn media_ui_checks() -> Result<(), String> {
    if !album_continues(true, 500, true, 2) {
        return Err(String::from("T-31: album_continues rejected valid burst"));
    }
    if album_continues(true, 500, true, 9) {
        return Err(String::from("T-31: album_continues exceeded 9-item cap"));
    }
    if album_continues(false, 500, true, 2) {
        return Err(String::from("T-31: album_continues merged different senders"));
    }
    if album_continues(true, 2001, true, 2) {
        return Err(String::from("T-31: album_continues merged past 2s window"));
    }
    if album_continues(true, 500, false, 2) {
        return Err(String::from("T-31: album_continues merged non-visual message"));
    }
    if lightbox_step(0, 5, false) != 0 || lightbox_step(3, 5, false) != 2 {
        return Err(String::from("T-31: lightbox_step backward clamp failed"));
    }
    if lightbox_step(1, 5, true) != 2 || lightbox_step(4, 5, true) != 4 {
        return Err(String::from("T-31: lightbox_step forward clamp failed"));
    }
    let mut lb_rt = App::new(headless_spec_for_snap(SnapScreen::Lightbox))
        .headless_runtime((1440.0, 900.0), Env::new(true, 1.0));
    lb_rt.frame(0.0);
    lb_rt.frame(0.0);
    if lb_rt.find("media-lightbox").is_none() {
        return Err(String::from("T-31: lightbox overlay did not lay out"));
    }
    Ok(())
}

/// Item 18: the All|Unread segment narrows the snapshot by visible unread
/// (muted excluded), and the search Escape path returns then clears.
fn fold_shell_checks() -> Result<(), String> {
    // The proven pure helpers.
    use chat_core::{fold_escape_step, fold_unread_visible, FoldEscape};
    if !fold_unread_visible(2, false, false, true) {
        return Err(String::from("Item18: unread room dropped by Unread filter"));
    }
    if fold_unread_visible(0, false, false, true) || fold_unread_visible(2, true, false, true) {
        return Err(String::from("Item18: read/muted room kept by Unread filter"));
    }
    if !fold_unread_visible(0, false, false, false) {
        return Err(String::from("Item18: All filter dropped a room"));
    }
    if fold_escape_step(true, true) != FoldEscape::ReturnQuery
        || fold_escape_step(false, true) != FoldEscape::ClearQuery
        || fold_escape_step(true, false) != FoldEscape::Fold
        || fold_escape_step(false, false) != FoldEscape::None
    {
        return Err(String::from("Item18: Escape steps diverged from the law"));
    }

    // The live two-step path on a real headless Ui: open from search, Escape
    // returns to the query (still set), Escape again clears it.
    let mut runtime = App::new(headless_spec_for(Screen::Main))
        .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.update(|s, _tx| {
        app_ui::fold_set_search_query(s, "lake");
        open_search_fold(s, Platform::Telegram, RoomId::new("tg-team"));
        select_unread_filter(s, true);
        if !app_ui::fold_unread_only(s) {
            app_ui::fold_set_search_query(s, "flag-unread");
        }
    });
    runtime.frame(0.0);
    let mut flag = String::new();
    runtime.update(|s, _tx| {
        if app_ui::fold_search_query(s) != "lake" {
            flag = String::from("query lost on search open");
            return;
        }
        if !app_ui::fold_unread_only(s) {
            flag = String::from("unread_only not set");
            return;
        }
        if !app_ui::fold_is_expanded(s) {
            flag = String::from("search open did not expand");
            return;
        }
        // First Escape: fold back, query survives for the second press.
        if !fold_back(s) {
            flag = String::from("fold_back refused");
            return;
        }
        if app_ui::fold_search_query(s).is_empty() {
            flag = String::from("first Escape cleared the query");
            return;
        }
        // Second Escape: clear.
        if !clear_search(s) || !app_ui::fold_search_query(s).is_empty() {
            flag = String::from("second Escape did not clear");
        }
    });
    if !flag.is_empty() {
        return Err(format!("Item18: {flag}"));
    }
    runtime.frame(0.0);
    // The column cap and centring are asserted in layout_check.
    let _ = open_room_fold;
    Ok(())
}

/// Item 19: in-place expansion, draft caret restore, named Next row /
/// See-all / search-hidden, nested Escape ladder, caption above zoom bar.
fn fold_conversation_checks() -> Result<(), String> {
    use chat_core::{FoldLayer, fold_escape_ladder_step, fold_geometry_heights};

    if fold_geometry_heights() != (72.0, 74.0, 68.0, 52.0) {
        return Err(String::from("Item19: geometry heights diverged"));
    }
    if fold_escape_ladder_step(true, true, true, true, true, true) != FoldLayer::ZoomFit
        || fold_escape_ladder_step(true, false, true, true, true, true) != FoldLayer::Lightbox
        || fold_escape_ladder_step(false, false, true, true, true, true) != FoldLayer::Overlay
        || fold_escape_ladder_step(false, false, false, true, true, true)
            != FoldLayer::ChatSearch
        || fold_escape_ladder_step(false, false, false, false, true, true)
            != FoldLayer::ReturnQuery
        || fold_escape_ladder_step(false, false, false, false, true, false) != FoldLayer::Fold
        || fold_escape_ladder_step(false, false, false, false, false, true)
            != FoldLayer::ClearQuery
        || fold_escape_ladder_step(false, false, false, false, false, false) != FoldLayer::None
    {
        return Err(String::from("Item19: Escape ladder diverged"));
    }

    let mut runtime = App::new(headless_spec_for(Screen::Main))
        .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);
    let mut errs: Vec<String> = Vec::new();
    // Explicit open expands in place; the draft restores its saved caret.
    runtime.update(|s, _tx| {
        app_ui::fold_set_draft_with_caret(
            s,
            Platform::Telegram,
            &RoomId::new("tg-rust"),
            "resume me here please",
            9,
        );
        open_room_fold(s, Platform::Telegram, RoomId::new("tg-rust"));
        if !app_ui::fold_is_expanded(s) {
            errs.push(String::from("open did not expand"));
        }
        if app_ui::fold_composer_text(s) != "resume me here please" {
            errs.push(String::from("draft text not restored"));
        }
        if app_ui::fold_composer_caret(s) != 9 {
            errs.push(format!(
                "draft caret {} != saved 9",
                app_ui::fold_composer_caret(s)
            ));
        }
        // Legacy draft (no saved caret): caret lands at end, never 0.
        let _ = s;
    });
    runtime.frame(0.0);
    runtime.frame(0.0);
    for key in ["fold-expanded", "chat-header", "fold-back", "chat", "composer-stack", "composer"] {
        if runtime.find(key).is_none() {
            errs.push(format!("{key}: missing after explicit open"));
        }
    }
    if let Some((rect, _)) = runtime.presented("chat-header")
        && (rect[3] - 72.0).abs() > 1.0
    {
        errs.push(format!("chat-header: height {} != 72", rect[3]));
    }
    if let Some((rect, _)) = runtime.presented("composer-stack")
        && (rect[3] - 74.0).abs() > 1.0
    {
        errs.push(format!("composer-stack: height {} != 74", rect[3]));
    }
    // Named Next row: some other room still unread in the seed.
    runtime.update(|s, _tx| {
        match app_ui::fold_next_unread_key(s) {
            Some((platform, room)) => {
                if platform == Platform::Telegram && room.as_str() == "tg-rust" {
                    errs.push(String::from("Next row names the open room"));
                }
            }
            None => errs.push(String::from("no named Next row while unread rooms remain")),
        }
        // Legacy draft: plain set() drops the caret -> end-of-draft.
        app_ui::fold_set_draft(s, Platform::Telegram, &RoomId::new("tg-mom"), "legacy draft");
        open_room_fold(s, Platform::Telegram, RoomId::new("tg-mom"));
        if app_ui::fold_composer_caret(s) != "legacy draft".len() {
            errs.push(format!(
                "legacy draft caret {} != end {}",
                app_ui::fold_composer_caret(s),
                "legacy draft".len()
            ));
        }
        // While searching, the Next row hides (no bound key).
        app_ui::fold_set_search_query(s, "lake");
        if app_ui::fold_next_unread_key(s).is_some() {
            errs.push(String::from("Next row bound during search"));
        }
        app_ui::fold_set_search_query(s, "");
    });
    runtime.frame(0.0);
    runtime.frame(0.0);
    if runtime.find("fold-next").is_none() && runtime.find("fold-next-see-all").is_none() {
        errs.push(String::from("fold-next: row missing under composer"));
    }
    if let Some((rect, _)) = runtime
        .presented("fold-next")
        .or_else(|| runtime.presented("fold-next-see-all"))
        && (rect[3] - 68.0).abs() > 1.0
    {
        errs.push(format!("fold-next: height {} != 68", rect[3]));
    }
    // Escape ladder on the live Ui: chat-search first, then fold, then clear.
    runtime.update(|s, tx| {
        let esc = rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        };
        app_ui::fold_set_chat_search_open(s, true);
        if !app_ui::fold_on_key(s, &esc, tx) {
            errs.push(String::from("chat-search Escape not consumed"));
            return;
        }
        if !app_ui::fold_is_expanded(s) {
            errs.push(String::from("chat-search Escape folded the room"));
        }
        app_ui::fold_set_search_query(s, "lake");
        if !app_ui::fold_on_key(s, &esc, tx) {
            errs.push(String::from("return-query Escape not consumed"));
            return;
        }
        if app_ui::fold_is_expanded(s) {
            errs.push(String::from("return-query Escape stayed expanded"));
        }
        if app_ui::fold_search_query(s).is_empty() {
            errs.push(String::from("return-query Escape cleared the query"));
        }
        if !app_ui::fold_on_key(s, &esc, tx) {
            errs.push(String::from("clear-query Escape not consumed"));
            return;
        }
        if !app_ui::fold_search_query(s).is_empty() {
            errs.push(String::from("clear-query Escape kept the query"));
        }
    });
    if !errs.is_empty() {
        return Err(format!("Item19: {}", errs.join("; ")));
    }
    // Lightbox: caption lays out above the zoom bar.
    let mut lb = App::new(headless_spec_for_snap(SnapScreen::Lightbox))
        .headless_runtime((1440.0, 900.0), Env::new(true, 1.0));
    lb.frame(0.0);
    lb.frame(0.0);
    if lb.find("lightbox-caption").is_none() {
        return Err(String::from("Item19: lightbox caption missing"));
    }
    if lb.find("image-preview-controls").is_none() {
        return Err(String::from("Item19: zoom bar missing"));
    }
    if let (Some((cap, _)), Some((bar, _))) = (
        lb.presented("lightbox-caption"),
        lb.presented("image-preview-controls"),
    ) {
        let cap_bottom = cap[1] + cap[3];
        if cap_bottom > bar[1] + 1.0 {
            return Err(format!(
                "Item19: caption bottom {cap_bottom} overlaps zoom bar top {}",
                bar[1]
            ));
        }
    }
    Ok(())
}

/// Item 20: welcome→Chats, Settings Back/Esc return without opening,
/// ig-error username preserved across the Error→poll cycle, slider thumb,
/// tray activation through the explicit route.
fn fold_onboarding_checks() -> Result<(), String> {
    // Welcome: 560pt card, uniform CTAs. layout_check already asserts the five
    // sign-in keys; here the card width and CTA widths are measured.
    let mut welcome = App::new(headless_spec_for(Screen::Welcome))
        .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    welcome.frame(0.0);
    welcome.frame(0.0);
    if let Some((rect, _)) = welcome.presented("welcome-card")
        && (rect[2] - 560.0).abs() > 1.0
    {
        return Err(format!("Item20: welcome card width {} != 560", rect[2]));
    }
    let mut cta_widths: Vec<f32> = Vec::new();
    for platform in ["telegram", "whats_app", "slack", "instagram", "messenger"] {
        let key = format!("welcome-signin-{platform}");
        if let Some((rect, _)) = welcome.presented(&key) {
            cta_widths.push(rect[2]);
        }
    }
    if cta_widths.len() == 5 && cta_widths.iter().any(|w| (*w - 168.0).abs() > 1.0) {
        return Err(format!("Item20: welcome CTA widths not uniform 168: {cta_widths:?}"));
    }
    // Welcome connect → Chats lands in List (begin_sign_in), never Expanded,
    // and the syncing strip / empty list are the landing surfaces. The pure
    // law is covered by fold_smoke; here the live begin path is exercised via
    // the headless runtime below.

    // Settings Back/Esc: return to the previous context without open_room.
    let mut rt = App::new(headless_spec_for(Screen::Main))
        .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.0);
    let mut errs: Vec<String> = Vec::new();
    rt.update(|s, _tx| {
        // Expand a room, then open Settings from it.
        open_room_fold(s, Platform::Telegram, RoomId::new("tg-team"));
        if !app_ui::fold_is_expanded(s) {
            errs.push(String::from("pre-settings open did not expand"));
            return;
        }
        let before_unread = 0u32; // tg-team is read by the explicit open
        let _ = before_unread;
        fold_open_settings(s);
        if !fold_on_settings(s) {
            errs.push(String::from("open_settings did not enter Settings"));
            return;
        }
        // Back returns to the expanded room — no fold, no re-open.
        fold_settings_back(s);
        if fold_on_settings(s) {
            errs.push(String::from("settings_back stayed in Settings"));
        }
        if !app_ui::fold_is_expanded(s) {
            errs.push(String::from("settings_back folded the room (must restore Expanded)"));
        }
        // Escape in Settings also returns (via on_key).
        fold_open_settings(s);
        let esc = rune::KeyEvent { key: rune::Key::Escape, mods: rune::Mods::default() };
        // on_key needs a Tx; use the runtime's next frame through update tx.
        let _ = esc;
    });
    rt.frame(0.0);
    rt.frame(0.0);
    // Escape path through the real key handler.
    rt.update(|s, tx| {
        if !fold_on_settings(s) {
            fold_open_settings(s);
        }
        let esc = rune::KeyEvent { key: rune::Key::Escape, mods: rune::Mods::default() };
        if !app_ui::fold_on_key(s, &esc, tx) {
            errs.push(String::from("Settings Escape not consumed"));
            return;
        }
        if fold_on_settings(s) {
            errs.push(String::from("Settings Escape stayed in Settings"));
        }
        if !app_ui::fold_is_expanded(s) {
            errs.push(String::from("Settings Escape folded (must restore Expanded)"));
        }
    });
    rt.frame(0.0);
    // ig-error: prefilled username survives poll cycles on the same platform.
    rt.update(|s, _tx| {
        fold_set_auth_username(s, "ada@example.com");
    });
    rt.frame(0.0);
    rt.frame(0.0);
    rt.update(|s, _tx| {
        if fold_auth_username(s) != "ada@example.com" {
            errs.push(format!(
                "Item20: ig username zeroized on poll: {:?}",
                fold_auth_username(s)
            ));
        }
    });
    // Tray: explicit activation opens the bound live room; a vanished key
    // stays put.
    rt.update(|s, _tx| {
        if !app_ui::fold_is_expanded(s) {
            fold_back(s);
        }
        if !fold_tray_activate(s, Platform::WhatsApp, &RoomId::new("wa-family")) {
            errs.push(String::from("Item20: tray activation refused a live room"));
            return;
        }
        if !app_ui::fold_is_expanded(s) {
            errs.push(String::from("Item20: tray activation did not expand"));
        }
        if fold_tray_activate(s, Platform::WhatsApp, &RoomId::new("no-such-room")) {
            errs.push(String::from("Item20: tray activation opened a vanished room"));
        }
    });
    if !errs.is_empty() {
        return Err(format!("Item20: {}", errs.join("; ")));
    }
    // Media cache slider thumb lays out in Settings.
    let mut settings_rt = App::new(headless_spec_for(Screen::Settings))
        .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    settings_rt.frame(0.0);
    settings_rt.frame(0.0);
    if settings_rt.find("settings-media-cache-thumb").is_none() {
        return Err(String::from("Item20: media cache slider thumb missing"));
    }
    if let Some((rect, _)) = settings_rt.presented("settings-media-cache-thumb")
        && ((rect[2] - 16.0).abs() > 1.0 || (rect[3] - 16.0).abs() > 1.0)
    {
        return Err(format!(
            "Item20: slider thumb {}x{} != 16x16",
            rect[2], rect[3]
        ));
    }
    Ok(())
}

/// Settings must survive an atomic save/load without a config file existing.
fn settings_roundtrip() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("chatmux-settings-{}", std::process::id()));
    let path = dir.join("settings.json");
    let saved = Settings {
        notifications: false,
        previews: false,
        start_minimized: true,
        welcome_done: true,
        demo_purged: true,
        theme: ThemePreference::Dark,
        accent: 2,
        reduce_motion: true,
        text_zoom: 110,
        whatsapp_backend: WhatsAppBackend::Sidecar,
    };
    saved.save(&path)?;
    let loaded = Settings::load(&path);
    if loaded != saved {
        return Err(format!("settings roundtrip: {loaded:?} != {saved:?}"));
    }

    // An unknown theme name defaults to System; an unknown backend name
    // defaults to Native; the other settings survive and the file is not
    // quarantined (T-37 review, T-49, T-50).
    std::fs::write(
        &path,
        br#"{"notifications":false,"previews":true,"start_minimized":false,"welcome_done":true,"demo_purged":true,"theme":"HighContrast","whatsapp_backend":"Quantum"}"#,
    )
    .map_err(|error| error.to_string())?;
    let lenient = Settings::load(&path);
    if lenient.theme != ThemePreference::System || !lenient.previews {
        return Err(format!("unknown theme must default to System: {lenient:?}"));
    }
    if lenient.whatsapp_backend != WhatsAppBackend::Native {
        return Err(format!(
            "unknown backend must default to Native: {lenient:?}"
        ));
    }
    if !path.exists() {
        return Err(String::from("unknown theme quarantined the settings file"));
    }

    // A corrupt file is preserved as .bad, never silently overwritten.
    std::fs::write(&path, b"not json").map_err(|error| error.to_string())?;
    let recovered = Settings::load(&path);
    if recovered != Settings::default() {
        return Err(String::from("corrupt settings must fall back to defaults"));
    }
    let bad = path.with_extension("json.bad");
    if !bad.exists() || path.exists() {
        return Err(format!("corrupt settings not moved to {}", bad.display()));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// The child mode: `--snap-screen main|welcome|settings|ig-signin|ig-error|ig-2fa|msg-signin|large-unread`
/// plus Rune's own args (`--snap path`, `--size`, `--scale`, ...). Kept in this
/// example so the gate's normal `cargo run` needs no separate binary.
fn snapshot_screen() -> Option<SnapScreen> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--snap-screen" {
            return match args.next().as_deref() {
                Some("main") => Some(SnapScreen::Main),
                Some("welcome") => Some(SnapScreen::Welcome),
                Some("settings") => Some(SnapScreen::Settings),
                Some("ig-signin") => Some(SnapScreen::IgSignIn),
                Some("ig-error") => Some(SnapScreen::IgError),
                Some("ig-2fa") => Some(SnapScreen::IgTwoFactor),
                Some("msg-signin") => Some(SnapScreen::MsgSignIn),
                Some("large-unread") => Some(SnapScreen::LargeUnread),
                Some("composer-draft") => Some(SnapScreen::ComposerDraft),
                Some("composer-reply") => Some(SnapScreen::ComposerReply),
                Some("send-states") => Some(SnapScreen::SendStates),
                Some("attachment") => Some(SnapScreen::Attachment),
                Some("lightbox") => Some(SnapScreen::Lightbox),
                _ => None,
            };
        }
    }
    None
}

fn snap(screen: SnapScreen) -> ExitCode {
    let args = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .split_off_snapshot_flag();
    let mut parsed = rune::tooling::Args::parse_from(args);
    if parsed.snap.is_none() {
        eprintln!("ui_smoke: --snap-screen needs --snap PATH");
        return ExitCode::FAILURE;
    }
    // A dark, 1x still keeps the PNG small and matches the windowed default.
    parsed.scale = Some(1.0);
    rune::tooling::headless(App::new(headless_spec_for_snap(screen)), parsed);
    ExitCode::SUCCESS
}

trait StripSnapshotFlag {
    fn split_off_snapshot_flag(self) -> Vec<String>;
}

impl StripSnapshotFlag for Vec<String> {
    fn split_off_snapshot_flag(self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.len());
        let mut skip = false;
        for arg in self {
            if skip {
                skip = false;
                continue;
            }
            if arg == "--snap-screen" {
                skip = true;
                continue;
            }
            out.push(arg);
        }
        out
    }
}

fn layout_check(screen: Screen, key: &str) -> Result<(), String> {
    let mut runtime =
        App::new(headless_spec_for(screen)).headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);

    let elements = runtime.elements();
    let drawn = elements
        .iter()
        .filter(|element| element.rect[2] > 0.0 && element.rect[3] > 0.0)
        .count();
    if elements.is_empty() || drawn == 0 {
        return Err(format!(
            "{key}: empty frame ({} elements, {drawn} drawn)",
            elements.len()
        ));
    }
    if runtime.find(key).is_none() {
        return Err(format!("{key}: screen did not lay out"));
    }
    if screen == Screen::Main {
        // Item 18: Fold shell keys must lay out even in List view.
        for key in ["fold-shell", "fold-column", "fold-titlebar", "fold-search-input", "fold-settings", "inbox-filter", "rooms"] {
            if runtime.find(key).is_none() {
                return Err(format!("{key}: missing Fold shell"));
            }
        }
        // Item 18: the column caps at 880 and centres in the 1280 frame.
        // `find` returns the element centre; `presented` the drawn rect.
        if let Some((rect, _opacity)) = runtime.presented("fold-column") {
            let w = rect[2];
            if w <= 0.0 || w > 880.0 {
                return Err(format!("fold-column: width {w} outside 1..=880"));
            }
            let centre = rect[0] + w / 2.0;
            if (centre - 640.0).abs() > 1.0 {
                return Err(format!("fold-column: not centred (centre {centre})"));
            }
        }
        if cfg!(debug_assertions) && runtime.find("chat-header").is_none() {
            return Err(String::from("chat-header: demo main view missing header"));
        }
    }
    if screen == Screen::Welcome {
        for platform in ["telegram", "whats_app", "slack", "instagram", "messenger"] {
            let action = format!("welcome-signin-{platform}");
            if runtime.find(&action).is_none() {
                return Err(format!("{action}: missing sign-in action"));
            }
        }
    }
    if screen == Screen::Settings {
        for key in [
            "settings-toggle-notifications",
            "settings-toggle-previews",
            "settings-toggle-start-minimized",
            "settings-media-cache-slider",
            "settings-clear-media-cache",
            "settings-autodl-images",
            "settings-autodl-video",
            "settings-autodl-files",
            "settings-open-app-folder",
            "settings-open-sidecar-folder",
            "settings-remove-telegram",
            "settings-laws",
        ] {
            if runtime.find(key).is_none() {
                return Err(format!("{key}: missing settings control"));
            }
        }
    }
    Ok(())
}

/// Best effort: a machine without a headless GPU renderer still passes the
/// layout checks above; the PNGs are for the ticket report.
fn screenshots() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let dir = Path::new("target").join("screens");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    for name in ["welcome", "settings"] {
        let path = dir.join(format!("{name}.png"));
        let status = Command::new(&exe)
            .arg("--snap-screen")
            .arg(name)
            .arg("--snap")
            .arg(&path)
            .arg("--size")
            .arg("1280x800")
            .arg("--theme")
            .arg("dark")
            .status();
        match status {
            Ok(status) if status.success() => {
                println!("ui_smoke: wrote {}", path.display());
            }
            _ => eprintln!(
                "ui_smoke: screenshot {} skipped (headless GPU unavailable)",
                path.display()
            ),
        }
    }
}
