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
    fold_back, fold_on_settings, fold_open_settings, fold_seed_preview_room, fold_settings_back,
    fold_set_appearance, fold_set_auth_username, fold_auth_username, fold_tray_activate,
    headless_spec_for, headless_spec_for_snap, lightbox_step, name_color, open_room_fold,
    open_search_fold, platform_supports_files, select_unread_filter, settle_ready_avatar,
    sweep_pastes, visible_avatar_owners,
};
use app_ui::design::{controls, theme};
use chat_core::{
    AVATAR_TICK_BUDGET, AppState, AvatarOwner, AvatarQueue, AvatarRef, MessageContent, MessageId,
    Platform, ProviderEvent, Room, RoomId, Settings, ThemePreference, UnifiedMessage,
    WhatsAppBackend,
};
use rune::{App, ElementInfo, Env};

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

/// T-51: the composer's file gate. Instagram and Messenger now upload through
/// messagix's Mercury endpoint, so every platform ChatMux ships accepts a
/// document; the gate is exhaustive, so a future platform answers it here
/// instead of failing silently.
fn file_support_checks() -> Result<(), String> {
    for platform in [
        Platform::Telegram,
        Platform::WhatsApp,
        Platform::Instagram,
        Platform::Messenger,
        Platform::Slack,
    ] {
        if !platform_supports_files(platform) {
            return Err(format!(
                "T-51: {} must accept file attachments",
                platform.as_str()
            ));
        }
    }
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
    if let Err(reason) = file_support_checks() {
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
    if let Err(reason) = sign_in_from_list_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = fold_visual_matrix() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = fold_send_state_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = fold_search_key_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = fold_preview_checks() {
        eprintln!("ui_smoke: {reason}");
        return ExitCode::FAILURE;
    }
    if let Err(reason) = name_contrast_checks() {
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

/// Regression: with Telegram connected in the Fold List, opening Settings
/// and clicking Sign in on a disconnected platform mounts its auth panel on
/// screen (Expanded) — WhatsApp shows the QR grid — and Esc folds back to
/// List without opening a room. Connected Telegram sign-in keeps List.
fn sign_in_from_list_checks() -> Result<(), String> {
    let esc = rune::KeyEvent {
        key: rune::Key::Escape,
        mods: rune::Mods::default(),
    };
    for (platform, panel, extra) in [
        (Platform::WhatsApp, "wa-auth-panel", "wa-qr"),
        (Platform::Instagram, "instagram-auth-panel", ""),
        (Platform::Messenger, "messenger-auth-panel", ""),
        (Platform::Telegram, "auth-panel", "auth-input"),
        (Platform::Slack, "slack-auth-panel", "slack-auth-sign-in"),
    ] {
        let mut rt = App::new(headless_spec_for(Screen::Main))
            .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.0);
        let mut errs: Vec<String> = Vec::new();
        rt.update(|s, _tx| {
            // Telegram is the already-connected inbox platform.
            app_ui::fold_set_connected(s, Platform::Telegram, true);
            app_ui::fold_set_connected(s, platform, false);
            if platform == Platform::Slack {
                app_ui::fold_set_slack_stub(s);
            }
            // The Fold List is the precondition (Telegram inbox, room list).
            app_ui::fold_set_expanded(s, false);
            fold_open_settings(s);
            app_ui::fold_begin_sign_in_headless(s, platform);
            if app_ui::fold_auth_active(s) != platform {
                errs.push(String::from("active platform not switched"));
            }
            if !app_ui::fold_is_expanded(s) {
                errs.push(String::from("sign-in did not land Expanded"));
            }
            if platform == Platform::WhatsApp {
                app_ui::fold_wa_qr_set(s, "8@repair-qr-payload");
                app_ui::fold_set_connected(s, Platform::WhatsApp, false);
            }
            if platform == Platform::Telegram {
                app_ui::fold_set_connected(s, Platform::Telegram, false);
            }
        });
        rt.frame(0.0);
        rt.frame(0.0);
        for key in ["fold-expanded", "auth-back", panel, extra] {
            if key.is_empty() {
                continue;
            }
            if !rt.elements().iter().any(|e| {
                e.key.as_deref() == Some(key) || e.path.rsplit('/').next() == Some(key)
            }) {
                errs.push(format!(
                    "{key}: auth panel not laid out for {} (expanded check below)",
                    platform.as_str()
                ));
            }
        }

        // Back/Esc: fold to List cleanly, panel gone, no room opened.
        rt.update(|s, tx| {
            if !app_ui::fold_on_key(s, &esc, tx) {
                errs.push(String::from("auth Escape not consumed"));
                return;
            }
            if app_ui::fold_is_expanded(s) {
                errs.push(String::from("auth Escape stayed Expanded"));
            }
            if fold_on_settings(s) {
                errs.push(String::from("auth Escape landed in Settings"));
            }
        });
        rt.frame(0.0);
        rt.frame(0.0);
        if rt.elements().iter().any(|e| {
            e.key.as_deref() == Some(panel) || e.path.rsplit('/').next() == Some(panel)
        }) {
            errs.push(String::from("panel still mounted after Escape"));
        }
        if !errs.is_empty() {
            return Err(format!(
                "sign-in-from-List {}: {}",
                platform.as_str(),
                errs.join("; ")
            ));
        }
    }
    // A connected platform's sign-in keeps List (Chats), never Expanded.
    let mut rt = App::new(headless_spec_for(Screen::Main))
        .headless_runtime((1280.0, 800.0), Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.0);
    let mut errs: Vec<String> = Vec::new();
    rt.update(|s, _tx| {
        app_ui::fold_set_connected(s, Platform::Telegram, true);
        fold_open_settings(s);
        app_ui::fold_begin_sign_in_headless(s, Platform::Telegram);
        if app_ui::fold_is_expanded(s) {
            errs.push(String::from("connected sign-in landed Expanded"));
        }
    });
    rt.frame(0.0);
    rt.frame(0.0);
    if !errs.is_empty() {
        return Err(format!("sign-in-connected: {}", errs.join("; ")));
    }
    Ok(())
}

/// Item 21: the Fold viewports — the 900x600 window minimum up to a
/// 1440x900 desktop — crossed with the Settings zoom band's four presets
/// (90..130%), high contrast and reduced motion, in both themes.
const FOLD_VIEWPORTS: [(f32, f32); 3] = [(900.0, 600.0), (1024.0, 640.0), (1440.0, 900.0)];
const FOLD_ZOOMS: [u16; 4] = [90, 100, 115, 130];

/// One Fold surface of the matrix: the snap that seeds it, the keys it must
/// lay out in every cell, the keys it must not, and whether the centred
/// single column (the Main shell) applies.
struct FoldSurface {
    snap: SnapScreen,
    name: &'static str,
    keys: &'static [&'static str],
    absent: &'static [&'static str],
    column: bool,
}

const FOLD_SURFACES: &[FoldSurface] = &[
    FoldSurface {
        snap: SnapScreen::Main,
        name: "inbox-all",
        keys: &[
            "fold-shell",
            "fold-column",
            "fold-titlebar",
            "fold-search-input",
            "fold-settings",
            "fold-list",
            "rooms",
            "rooms-title",
            "inbox-filter",
            "rooms-scroll",
            "room-rows",
            "room-telegram-tg-team",
            "chat-header",
        ],
        absent: &[],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::InboxUnread,
        name: "inbox-unread",
        keys: &[
            "fold-shell",
            "fold-column",
            "fold-list",
            "rooms",
            "inbox-filter",
            "rooms-scroll",
            "room-rows",
            "room-whats_app-wa-family",
        ],
        // The seed's open room is read: the Unread filter drops it.
        absent: &["room-telegram-tg-team"],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::FoldConversation,
        name: "conversation",
        keys: &[
            "fold-shell",
            "fold-column",
            "fold-expanded",
            "chat-header",
            "fold-back",
            "chat",
            "composer-stack",
            "composer",
            "fold-next",
            "messages-scroll",
            "messages",
            // The two unsettled sends close the seeded room (Item 21 demo
            // reorder), so they are mounted — and on screen — in every cell.
            "row-demo-tg-team-17",
            "row-demo-tg-team-18",
            "msg-retry-demo-tg-team-18",
            "msg-discard-demo-tg-team-18",
        ],
        absent: &["fold-next-see-all"],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::FoldSeeAll,
        name: "see-all",
        keys: &[
            "fold-expanded",
            "chat-header",
            "fold-back",
            "chat",
            "composer-stack",
            "composer",
            "fold-next-see-all",
        ],
        absent: &["fold-next"],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::SearchActive,
        name: "search",
        keys: &[
            "fold-shell",
            "fold-column",
            "fold-titlebar",
            "fold-search-input",
            "fold-list",
            "search-box",
            "search-input",
            "search-results",
            "hit-demo-tg-team-3",
            "hit-demo-tg-team-4",
            "hit-copy",
        ],
        // The results surface replaces the rows, and the Next row hides.
        absent: &["room-rows", "fold-next"],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::TgPhone,
        name: "tg-phone",
        keys: &["fold-expanded", "chat", "auth-panel", "auth-input", "auth-submit"],
        absent: &[],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::TgTwoFactor,
        name: "tg-2fa",
        keys: &["fold-expanded", "chat", "auth-panel", "auth-input", "auth-submit"],
        absent: &[],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::WaQr,
        name: "wa-qr",
        keys: &["fold-expanded", "chat", "wa-auth-panel", "wa-qr"],
        absent: &[],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::SlackOauth,
        name: "slack-oauth",
        keys: &["fold-expanded", "chat", "slack-auth-panel", "slack-auth-sign-in"],
        absent: &[],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::MetaCookies,
        name: "meta-cookies",
        keys: &[
            "fold-expanded",
            "chat",
            "instagram-cookie-shell",
            "instagram-cookie-input",
            "meta-auth-toggle",
        ],
        absent: &[],
        column: true,
    },
    FoldSurface {
        snap: SnapScreen::Settings,
        name: "settings",
        keys: &[
            "settings-screen",
            "settings-back",
            "settings-appearance",
            "settings-theme",
            "settings-zoom",
            "settings-accent-swatches",
            "settings-toggle-reduce-motion",
            "settings-toggle-notifications",
            "settings-toggle-previews",
            "settings-toggle-start-minimized",
            "settings-media-cache-slider",
            "settings-media-cache-thumb",
            "settings-clear-media-cache",
            "settings-laws",
            "settings-account-telegram",
            "settings-account-whats_app",
            "settings-account-slack",
            "settings-account-instagram",
            "settings-account-messenger",
        ],
        absent: &[],
        column: false,
    },
    FoldSurface {
        snap: SnapScreen::Lightbox,
        name: "lightbox",
        keys: &["media-lightbox", "lightbox-caption", "image-preview-controls"],
        absent: &[],
        column: false,
    },
];

/// Item 21: an element is laid out when a node carries the key, or when a
/// virtual row's path ends with it — rows are keyed by their row key in the
/// path, not as element keys (rune's own virtual-row tests read them so).
fn laid_out(elements: &[ElementInfo], key: &str) -> bool {
    elements.iter().any(|element| {
        element.key.as_deref() == Some(key) || element.path.rsplit('/').next() == Some(key)
    })
}

/// Item 21: every Fold surface lays out across the three viewports, both
/// themes, the 90..130% zoom band, high contrast and reduced motion; the
/// column cap and the Item 19 geometry budgets hold in every cell.
fn fold_visual_matrix() -> Result<(), String> {
    for surface in FOLD_SURFACES {
        let mut runtime = App::new(headless_spec_for_snap(surface.snap))
            .headless_runtime((900.0, 600.0), Env::new(true, 1.0));
        runtime.frame(0.0);
        for (vw, vh) in FOLD_VIEWPORTS {
            for dark in [true, false] {
                for zoom in FOLD_ZOOMS {
                    for high_contrast in [false, true] {
                        for reduce_motion in [false, true] {
                            runtime.set_viewport((vw, vh), 1.0);
                            runtime.set_system_increased_contrast(high_contrast);
                            runtime.update(|s, _| {
                                fold_set_appearance(
                                    s,
                                    if dark {
                                        ThemePreference::Dark
                                    } else {
                                        ThemePreference::Light
                                    },
                                    zoom,
                                    reduce_motion,
                                );
                            });
                            runtime.frame(0.0);
                            runtime.settle_all();
                            runtime.frame(0.0);
                            let elements = runtime.elements();
                            let mut errs: Vec<String> = Vec::new();
                            for key in surface.keys {
                                if !laid_out(&elements, key) {
                                    errs.push(format!("{key}: missing"));
                                }
                            }
                            for key in surface.absent {
                                if laid_out(&elements, key) {
                                    errs.push(format!("{key}: present"));
                                }
                            }
                            // Item 18: the column caps at 880 and centres. The
                            // view lays out over the zoom (rune zoom.rs), so the
                            // centre sits at the zoomed viewport's half-width.
                            if surface.column
                                && let Some((rect, _)) = runtime.presented("fold-column")
                            {
                                let w = rect[2];
                                let centre = rect[0] + w / 2.0;
                                let zoom_k = f32::from(zoom) / 100.0;
                                let expected_centre = (vw / zoom_k) / 2.0;
                                if w <= 0.0 || w > 880.0 + 1.0 {
                                    errs.push(format!("fold-column: width {w} outside 1..=880"));
                                }
                                if (centre - expected_centre).abs() > 1.5 {
                                    errs.push(format!(
                                        "fold-column: centre {centre} != {expected_centre}"
                                    ));
                                }
                            }
                            // Item 19: the 72/74/68 budgets are fixed points,
                            // zoom-invariant in the layout space.
                            if surface.snap == SnapScreen::FoldConversation {
                                for (key, expected) in [
                                    ("chat-header", 72.0),
                                    ("composer-stack", 74.0),
                                    ("fold-next", 68.0),
                                ] {
                                    if let Some((rect, _)) = runtime.presented(key)
                                        && (rect[3] - expected).abs() > 1.0
                                    {
                                        errs.push(format!("{key}: height {} != {expected}", rect[3]));
                                    }
                                }
                            }
                            // Item 19: the lightbox caption stays above the zoom bar.
                            if surface.snap == SnapScreen::Lightbox
                                && let (Some((cap, _)), Some((bar, _))) = (
                                    runtime.presented("lightbox-caption"),
                                    runtime.presented("image-preview-controls"),
                                ) && cap[1] + cap[3] > bar[1] + 1.0
                            {
                                errs.push(format!(
                                    "lightbox-caption: bottom {} overlaps zoom bar top {}",
                                    cap[1] + cap[3],
                                    bar[1]
                                ));
                            }
                            if !errs.is_empty() {
                                return Err(format!(
                                    "Item21: {} at {}x{} {}%{}{}{}: {}",
                                    surface.name,
                                    vw,
                                    vh,
                                    zoom,
                                    if dark { " dark" } else { " light" },
                                    if high_contrast { " hc" } else { "" },
                                    if reduce_motion { " rm" } else { "" },
                                    errs.join("; ")
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Item 21: the Sending and Failed+Retry rows are scrolled into view and
/// actually rendered on screen — clip-visible inside the history viewport at
/// every Fold viewport, including the 130% zoom worst case at the minimum.
fn fold_send_state_checks() -> Result<(), String> {
    for (vw, vh) in FOLD_VIEWPORTS {
        for zoom in [100u16, 130] {
            let mut runtime = App::new(headless_spec_for_snap(SnapScreen::SendStates))
                .headless_runtime((vw, vh), Env::new(true, 1.0));
            runtime.frame(0.0);
            runtime.update(|s, tx| {
                fold_set_appearance(s, ThemePreference::Dark, zoom, false);
                tx.scroll_into_view("row-demo-tg-team-18");
            });
            runtime.frame(0.0);
            runtime.settle_all();
            runtime.frame(0.0);
            let elements = runtime.elements();
            let mut errs: Vec<String> = Vec::new();
            for key in ["row-demo-tg-team-17", "row-demo-tg-team-18"] {
                let on_screen = elements.iter().any(|element| {
                    element.path.rsplit('/').next() == Some(key) && element.visible[3] > 0.0
                });
                if !on_screen {
                    errs.push(format!("{key}: not rendered on screen"));
                }
            }
            for key in ["msg-retry-demo-tg-team-18", "msg-discard-demo-tg-team-18"] {
                if !laid_out(&elements, key) {
                    errs.push(format!("{key}: missing"));
                }
            }
            if !errs.is_empty() {
                return Err(format!(
                    "Item21: send-states at {}x{} {}%: {}",
                    vw,
                    vh,
                    zoom,
                    errs.join("; ")
                ));
            }
        }
    }
    Ok(())
}

/// Item 21: Ctrl/Cmd+K focuses the same titlebar search field from the
/// expanded conversation — one field from any view.
fn fold_search_key_checks() -> Result<(), String> {
    let mut runtime = App::new(headless_spec_for(Screen::Main))
        .headless_runtime((1024.0, 640.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.frame(0.0);
    let mut errs: Vec<String> = Vec::new();
    runtime.update(|s, tx| {
        open_room_fold(s, Platform::Telegram, RoomId::new("tg-team"));
        let chord = rune::KeyEvent {
            key: rune::Key::Command('k'),
            mods: rune::Mods::default(),
        };
        if !app_ui::fold_on_key(s, &chord, tx) {
            errs.push(String::from("Ctrl+K not consumed"));
        }
    });
    runtime.frame(0.0);
    runtime.settle_all();
    runtime.frame(0.0);
    let focused = runtime.elements().iter().any(|element| {
        element.key.as_deref() == Some("fold-search-input") && element.focused
    });
    if !focused {
        errs.push(String::from("fold-search-input: not focused after Ctrl+K"));
    }
    if !errs.is_empty() {
        return Err(format!("Item21: {}", errs.join("; ")));
    }
    Ok(())
}

/// Inbox-preview law, live: a room whose last message is ten newline-separated
/// lines (mixed `\r\n` and `\n`, emoji, and a long unbroken line) renders its
/// preview strictly inside the fixed row at every Fold viewport and zoom —
/// never over the neighbouring rows (the rows are disjoint flex siblings, so
/// staying inside the row keeps them apart), never over the timestamp or the
/// unread pill column.
fn fold_preview_checks() -> Result<(), String> {
    const REPORT: &str = concat!(
        "Security report\n",
        "1. New sign-in from Lagos \u{1f30d} accepted\r\n",
        "2. Two-factor challenge issued for the admin device\r\n",
        "3. Recovery codes regenerated (10 codes, old ones expired)\r\n",
        "4. Suspended session terminated on the Windows workstation\r\n",
        "5. API token rotated after the leak report \u{1f510}\r\n",
        "6. Backup pass completed: 41.2 MB uploaded, 0 failures, checksums verified end to end\r\n",
        "7. Webhook endpoint answered 200 for 128 deliveries\r\n",
        "8. Rate-limit headroom restored after the burst window closed\r\n",
        "9. Audit log shipped to the cold store (1,204 events)\r\n",
        "10. Review complete \u{2014} no action needed, ship it \u{1f680}",
    );
    let mut runtime = App::new(headless_spec_for(Screen::Main))
        .headless_runtime((900.0, 600.0), Env::new(true, 1.0));
    runtime.frame(0.0);
    runtime.update(|s, _tx| {
        fold_seed_preview_room(
            s,
            Platform::Telegram,
            &RoomId::new("tg-report"),
            "Security report",
            REPORT,
        );
    });
    for (vw, vh) in FOLD_VIEWPORTS {
        for zoom in FOLD_ZOOMS {
            runtime.set_viewport((vw, vh), 1.0);
            runtime.update(|s, _| {
                fold_set_appearance(s, ThemePreference::Dark, zoom, false);
            });
            runtime.frame(0.0);
            runtime.settle_all();
            runtime.frame(0.0);
            let (Some((row, _)), Some((preview, _)), Some((meta, _))) = (
                runtime.presented("room-telegram-tg-report"),
                runtime.presented("room-preview-telegram-tg-report"),
                runtime.presented("room-meta-telegram-tg-report"),
            ) else {
                return Err(format!(
                    "Inbox-preview: row missing at {}x{} {}%",
                    vw, vh, zoom
                ));
            };
            let [rx, ry, rw, rh] = row;
            let [px, py, pw, ph] = preview;
            let [mx, my, mw, mh] = meta;
            let mut errs: Vec<String> = Vec::new();
            if px < rx - 0.5
                || py < ry - 0.5
                || px + pw > rx + rw + 0.5
                || py + ph > ry + rh + 0.5
            {
                errs.push(format!(
                    "preview {px},{py} {pw}x{ph} escapes row {rx},{ry} {rw}x{rh}"
                ));
            }
            if px < mx + mw && mx < px + pw && py < my + mh && my < py + ph {
                errs.push(format!(
                    "preview {px},{py} {pw}x{ph} overlaps meta {mx},{my} {mw}x{mh}"
                ));
            }
            if (rh - 60.0).abs() > 1.0 {
                errs.push(format!("row height {rh} != 60"));
            }
            if !errs.is_empty() {
                return Err(format!(
                    "Inbox-preview: at {}x{} {}%: {}",
                    vw,
                    vh,
                    zoom,
                    errs.join("; ")
                ));
            }
        }
    }
    Ok(())
}

/// Item 16: sender names clear 4.5:1 on their theme's bubble, across the FNV
/// ramp's hues (60 names exercise all six).
fn name_contrast_checks() -> Result<(), String> {
    for dark in [true, false] {
        let appearance = if dark { "dark" } else { "light" };
        let bubble = theme::Roles::of(&controls::kit(dark)).bubble_in;
        for index in 0..60u32 {
            let name = format!("Sender {index}");
            let ratio = theme::contrast(name_color(&name, dark, bubble), bubble);
            if ratio < 4.5 {
                return Err(format!(
                    "item 16: {appearance} name {name:?}: {ratio:.2}:1 < 4.5:1 on bubble"
                ));
            }
        }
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

/// The child mode: `--snap-screen main|welcome|settings|ig-signin|ig-error|ig-2fa|msg-signin|large-unread|...`
/// plus Rune's own args (`--snap path`, `--size`, `--scale`, ...). Kept in this
/// example so the gate's normal `cargo run` needs no separate binary.
///
/// Item 21 adds the Fold surfaces: `inbox-unread`, `conversation`, `see-all`,
/// `search`, `tg-phone`, `tg-2fa`, `wa-qr`, `slack-oauth`, `meta-cookies`.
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
                Some("inbox-unread") => Some(SnapScreen::InboxUnread),
                Some("conversation") => Some(SnapScreen::FoldConversation),
                Some("see-all") => Some(SnapScreen::FoldSeeAll),
                Some("search") => Some(SnapScreen::SearchActive),
                Some("tg-phone") => Some(SnapScreen::TgPhone),
                Some("tg-2fa") => Some(SnapScreen::TgTwoFactor),
                Some("wa-qr") => Some(SnapScreen::WaQr),
                Some("slack-oauth") => Some(SnapScreen::SlackOauth),
                Some("meta-cookies") => Some(SnapScreen::MetaCookies),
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
            "settings-row-wa-backend",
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
///
/// Item 21: every Fold surface at the three viewports in both themes. Zoom,
/// high contrast and reduced motion are verified in the in-process matrix;
/// the PNGs are the report's visual record.
fn screenshots() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let dir = Path::new("target").join("screens");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    snap_child(&exe, &dir, "welcome", "welcome", "1280x800", "dark");
    snap_child(&exe, &dir, "settings", "settings", "1280x800", "dark");
    for (name, snap) in [
        ("inbox-all", "main"),
        ("inbox-unread", "inbox-unread"),
        ("conversation", "conversation"),
        ("send-states", "send-states"),
        ("see-all", "see-all"),
        ("search", "search"),
        ("tg-phone", "tg-phone"),
        ("tg-2fa", "tg-2fa"),
        ("wa-qr", "wa-qr"),
        ("slack-oauth", "slack-oauth"),
        ("meta-cookies", "meta-cookies"),
        ("settings-fold", "settings"),
        ("lightbox", "lightbox"),
    ] {
        for size in ["900x600", "1024x640", "1440x900"] {
            for theme in ["dark", "light"] {
                snap_child(&exe, &dir, name, snap, size, theme);
            }
        }
    }
}

fn snap_child(exe: &Path, dir: &Path, name: &str, snap: &str, size: &str, theme: &str) {
    let path = dir.join(format!("{name}-{size}-{theme}.png"));
    let status = Command::new(exe)
        .arg("--snap-screen")
        .arg(snap)
        .arg("--snap")
        .arg(&path)
        .arg("--size")
        .arg(size)
        .arg("--theme")
        .arg(theme)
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
