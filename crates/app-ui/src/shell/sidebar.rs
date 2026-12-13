//! Platform filter sidebar: All chats + per-platform filter rows + Settings button.

use chat_core::{AppState, Platform, PlatformStatus, Room, platform_status};
use rune::tok::{Theme, radius, space, type_};
use rune::{El, TextStyle, col, el, row, text};

use crate::auth::{ensure_instagram, ensure_messenger, ensure_whatsapp, relink_button};
use crate::conversation::{first_room, open_room};
use crate::room_list::unread_badge;
use crate::{ALL_PLATFORMS, Screen, Ui, now_ms, platform_label, status_color, status_text, status_tooltip};

pub(crate) fn platform_sidebar(s: &Ui, t: Theme) -> El {
    let mut sidebar = col()
        .key("platforms")
        .w(188.0)
        .h_full()
        .px(space::S3)
        .py(16.0)
        .gap(space::S2)
        .fill(t.card.alpha(0.55));
    sidebar = sidebar.child(
        row()
            .h(34.0)
            .px(space::S2)
            .center_y()
            .child(text("ChatMux").font(type_::TITLE).color(t.text)),
    );
    sidebar = sidebar.child(all_chats_filter(s, t));
    for platform in ALL_PLATFORMS {
        sidebar = sidebar.child(platform_filter(s, t, platform));
    }
    sidebar = sidebar.child(el().grow(1.0));
    sidebar.child(
        row()
            .key("open-settings")
            .role("button")
            .label("Settings")
            .h(34.0)
            .px(space::S2)
            .gap(space::S2)
            .center_y()
            .radius(radius::MD)
            .hover(t.hover)
            .on_press(|s: &mut Ui| s.screen = Screen::Settings)
            .child(text("Settings").font(type_::LABEL).color(t.text_secondary)),
    )
}

/// The unified inbox row. `None` filter means every platform, newest first.
fn all_chats_filter(s: &Ui, t: Theme) -> El {
    let active = s.filter.is_none();
    let unread = s.app.total_unread(now_ms());
    row()
        .key("filter-all")
        .role("button")
        .label("All chats")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .gap(space::S2)
        .center_y()
        .radius(radius::MD)
        .fill(if active { t.hover } else { t.card.alpha(0.0) })
        .hover(t.hover)
        .on_press(|s: &mut Ui| select_filter(s, None))
        .child(
            text("All chats")
                .font(type_::BODY)
                .color(if active { t.text } else { t.text_secondary })
                .grow(1.0),
        )
        .child(unread_badge(unread, t, false, true))
}

/// T-33: full name (absent on the Rust side; delivered as the room name) beats
/// a push name, which beats the JID fallback. Mirrors `app_state_name`.
pub(crate) fn room_title(s: &Ui, room: &Room) -> String {
    s.app.room_title(room)
}

/// T-33: the missed-history state overrides the derived phase, so a linked
/// WhatsApp device with almost no rows never reads "Up to date".
pub(crate) fn displayed_platform_status(s: &Ui, platform: Platform) -> PlatformStatus {
    if platform == Platform::WhatsApp && s.wa_history_missing {
        return PlatformStatus::HistoryMissing;
    }
    let sync = s.app.sync_state(platform);
    platform_status(s.app.auth_state(platform), sync.map(|state| state.phase()))
}

/// One platform filter: name, unread count and the T-26 status line.
fn platform_filter(s: &Ui, t: Theme, platform: Platform) -> El {
    let active = s.filter == Some(platform);
    let sync = s.app.sync_state(platform);
    let status = displayed_platform_status(s, platform);
    let tooltip = status_tooltip(platform, status, sync);
    let unread = platform_unread(&s.app, platform, now_ms());
    col()
        .key(format!("platform-{}", platform.as_str()))
        .w_full()
        .help(tooltip)
        .px(space::S2)
        .py(5.0)
        .gap(1.0)
        .radius(radius::MD)
        .fill(if active { t.hover } else { t.card.alpha(0.0) })
        .hover(t.hover)
        .on_press(move |s: &mut Ui| select_filter(s, Some(platform)))
        .child(
            row()
                .key(format!("platform-name-{}", platform.as_str()))
                .h(20.0)
                .gap(space::S2)
                .center_y()
                .child(
                    el().size(8.0, 8.0)
                        .radius(4.0)
                        .fill(status_color(status, t)),
                )
                .child(
                    text(platform_label(platform))
                        .font(type_::BODY)
                        .color(if active { t.text } else { t.text_secondary })
                        .grow(1.0),
                )
                .child(unread_badge(unread, t, false, true)),
        )
        .child(
            row()
                .key(format!("status-{}", platform.as_str()))
                .px(16.0)
                .gap(space::S2)
                .center_y()
                .child(
                    text(status_text(status, sync))
                        .font(TextStyle::new(9.5, 450.0))
                        .color(status_color(status, t)),
                )
                .child(if platform == Platform::WhatsApp && s.wa_history_missing {
                    relink_button(t)
                } else {
                    el()
                }),
        )
}

fn select_filter(s: &mut Ui, filter: Option<Platform>) {
    s.filter = filter;
    let Some(platform) = filter else {
        return;
    };
    s.screen = Screen::Main;
    s.active = platform;
    match first_room(&s.app, platform) {
        Some((platform, room_id)) => open_room(s, platform, room_id),
        None => s.selected = None,
    }
    match platform {
        Platform::WhatsApp => ensure_whatsapp(s),
        Platform::Instagram => ensure_instagram(s),
        Platform::Messenger => ensure_messenger(s),
        Platform::Telegram | Platform::Slack => {}
    }
}

fn platform_unread(app: &AppState, platform: Platform, now: i64) -> u32 {
    app.platform_unread(platform, now)
}
