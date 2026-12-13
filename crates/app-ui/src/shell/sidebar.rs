//! Platform filter sidebar built with `rune-kit`'s `Sidebar` and `SidebarRow`.

use chat_core::{AppState, Platform, PlatformStatus, Room, platform_status};
use rune::{El, col, el, row};
use rune_kit::Spinner;
use rune_kit::shell::{RowStatus, Sidebar, SidebarRow};

use crate::auth::{ensure_instagram, ensure_messenger, ensure_whatsapp, relink_button};
use crate::conversation::{first_room, open_room};
use crate::design::controls;
use crate::design::feedback::sync_progress;
use crate::design::icons::Icon;
use crate::design::theme;
use crate::shell::{AppTheme, platform_icon};
use crate::{ALL_PLATFORMS, Screen, Ui, now_ms, platform_label, status_color, status_text, status_tooltip};

pub(crate) fn platform_sidebar(s: &Ui, theme: &AppTheme) -> El {
    let unread_all = s.app.total_unread(now_ms());
    let shortcut = if cfg!(target_os = "macos") {
        "⌘K"
    } else {
        "Ctrl+K"
    };

    let mut sb = Sidebar::new()
        .label("Platforms")
        .inset(8.0)
        .header_gap(4.0)
        .header_padding(2.0, 8.0)
        .row_gap(2.0)
        .header(
            SidebarRow::new("Search")
                .icon(Icon::Search.glyph())
                .detail(shortcut)
                .on_select(|_s: &mut Ui, tx| tx.focus("search-input", true))
                .build(&theme.kit)
                .key("sidebar-search-shortcut"),
        )
        .header(
            SidebarRow::new("All chats")
                .avatar(
                    el().size(8.0, 8.0)
                        .radius(4.0)
                        .fill(theme.accent)
                        .a11y_hidden(),
                )
                .selected(s.filter.is_none())
                .trailing(if unread_all > 0 {
                    controls::badge(unread_all).build(&theme.kit)
                } else {
                    el()
                })
                .on_select(|s: &mut Ui, _tx| select_filter(s, None))
                .build(&theme.kit)
                .key("filter-all"),
        );

    for platform in ALL_PLATFORMS {
        sb = sb.child(platform_filter(s, theme, platform));
    }

    sb = sb.footer(
        SidebarRow::new("Settings")
            .icon(Icon::Settings.glyph())
            .selected(s.screen == Screen::Settings)
            .on_select(|s: &mut Ui, _tx| s.screen = Screen::Settings)
            .build(&theme.kit)
            .key("open-settings"),
    );

    col()
        .key("platforms")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(sb.build(&theme.kit))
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

fn sync_fraction(sync: Option<chat_core::SyncState>) -> Option<f32> {
    let sync = sync?;
    let total = sync.total().filter(|total| *total > 0)?;
    Some((sync.done() as f32 / total as f32).clamp(0.0, 1.0))
}

/// One platform filter: brand glyph, status subtitle, status indicator/spinner, unread pill,
/// and inline sync progress or re-link action when needed.
fn platform_filter(s: &Ui, theme: &AppTheme, platform: Platform) -> El {
    let active = s.filter == Some(platform);
    let sync = s.app.sync_state(platform);
    let status = displayed_platform_status(s, platform);
    let status_lbl = status_text(status, sync);
    let status_col = status_color(status, &theme.roles, &theme.kit);
    let tooltip = status_tooltip(platform, status, sync);
    let unread = platform_unread(&s.app, platform);

    let status_el = match status {
        PlatformStatus::Connecting | PlatformStatus::Syncing => row()
            .key(format!("status-{}", platform.as_str()))
            .size(16.0, 16.0)
            .center()
            .child(
                Spinner::new()
                    .size(12.0)
                    .color(status_col)
                    .build(&theme.kit),
            ),
        _ => el()
            .key(format!("status-{}", platform.as_str()))
            .size(7.0, 7.0)
            .radius(3.5)
            .fill(status_col),
    };

    let mut row_builder = SidebarRow::new(platform_label(platform))
        .height(44.0)
        .avatar(
            platform_icon(platform)
                .element(14.0, theme::brand(platform))
                .a11y_hidden(),
        )
        .subtitle(status_lbl.clone())
        .subtitle_color(status_col)
        .selected(active)
        .status(RowStatus::Other(status_el))
        .on_select(move |s: &mut Ui, _tx| select_filter(s, Some(platform)));

    if unread > 0 {
        row_builder = row_builder.trailing(controls::badge(unread).build(&theme.kit));
    }

    let mut block = col()
        .key(format!("platform-{}", platform.as_str()))
        .w_full()
        .gap(2.0)
        .help(tooltip)
        .child(
            row_builder
                .build(&theme.kit)
                .key(format!("platform-row-{}", platform.as_str())),
        );

    if status == PlatformStatus::Syncing {
        block = block.child(
            col().px(8.0).pb(4.0).child(sync_progress(
                &theme.kit,
                &format!("sync-{}", platform.as_str()),
                &status_lbl,
                sync_fraction(sync),
            )),
        );
    } else if status == PlatformStatus::HistoryMissing {
        block = block.child(
            row()
                .w_full()
                .pl(30.0)
                .pr(8.0)
                .pb(4.0)
                .child(relink_button(theme)),
        );
    }

    block
}

fn select_filter(s: &mut Ui, filter: Option<Platform>) {
    s.filter = filter;
    if let Some(platform) = filter {
        s.active = platform;
        if platform == Platform::WhatsApp {
            ensure_whatsapp(s);
        } else if platform == Platform::Instagram {
            ensure_instagram(s);
        } else if platform == Platform::Messenger {
            ensure_messenger(s);
        }
        if !s
            .selected
            .as_ref()
            .is_some_and(|(selected_platform, _)| *selected_platform == platform)
            && let Some((next_platform, next_room)) = first_room(&s.app, platform)
        {
            open_room(s, next_platform, next_room);
        }
    }
}

/// Unread count for one platform. Pure sum over its loaded rooms.
fn platform_unread(app: &AppState, platform: Platform) -> u32 {
    app.rooms()
        .filter(|room| room.platform == platform)
        .filter_map(|room| app.room(platform, &room.id))
        .map(chat_core::RoomState::unread_count)
        .fold(0_u32, u32::saturating_add)
}
