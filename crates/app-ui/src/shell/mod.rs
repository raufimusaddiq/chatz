//! Main window shell: theme/motion/a11y resolution, SplitView shell, toolbar, toast overlay, and keyboard shortcuts.

use chat_core::{FoldSignal, Platform, PlatformStatus, ThemePreference, fold_expand};
use rune::tok;
use rune::{Color, Cx, El, Key, KeyEvent, Spring, Tx, col, el, row, text};
use rune_kit::shell::{PaneMotion, SidebarPeek, SidebarToggle, SplitView, Toolbar, is_sidebar_toggle};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit};

use crate::auth::{relink_button, retry_button, sign_out_slack, welcome_view};
use crate::conversation::{auth_panel_for, chat_area, fold_back};
use crate::design::a11y;
use crate::design::avatar::Avatar;
use crate::design::chat_fx;
use crate::design::icons::Icon;
use crate::design::motion::Motion;
use crate::design::theme::{self, Roles};
use crate::design::window;
use crate::room_list::{platform_badge, room_list, toggle_room_mute};
use crate::settings::settings_view;
use crate::{Screen, Ui, now_ms, platform_label, status_color, status_text};

pub mod sidebar;

/// Resolved design tokens shared across all UI modules for one render pass.
#[derive(Clone, Debug)]
pub(crate) struct AppTheme {
    pub(crate) dark: bool,
    pub(crate) accent: Color,
    pub(crate) kit: Kit,
    pub(crate) roles: Roles,
    pub(crate) motion: Motion,
    pub(crate) ring: Color,
}

/// Resolves theme dark/light polarity, user/OS accent, reduced motion, zoom,
/// window caption tint, role tokens, and focus ring from persisted settings and Rune context.
pub(crate) fn theme_for(s: &Ui, cx: &mut Cx<Ui>) -> AppTheme {
    let dark = theme::theme_dark(s.settings.theme, cx.system_dark());
    let accent = if s.settings.theme == ThemePreference::System && s.settings.accent == 0 {
        cx.accent()
    } else {
        tok::accent(usize::from(s.settings.accent).min(5), dark)
    };
    let reduced = s.settings.reduce_motion || cx.system_reduced_motion();
    cx.reduced_motion(reduced);
    cx.zoom(f32::from(a11y::clamp_zoom(s.settings.text_zoom)) / 100.0);
    cx.caption_color(if dark { Color::WHITE } else { Color::BLACK });

    let raw_kit = theme::kit(dark, accent);
    let roles = Roles::of(&raw_kit);
    let kit = crate::design::controls::kit_with_accent(dark, accent);
    let motion = Motion::new(cx.is_reduced_motion());
    let ring = a11y::ring_color(cx, &roles);
    AppTheme {
        dark,
        accent,
        kit,
        roles,
        motion,
        ring,
    }
}

/// Top-level brand glyph for a messaging platform (`T-43`).
pub(crate) fn platform_icon(platform: Platform) -> Icon {
    match platform {
        Platform::Telegram => Icon::Telegram,
        Platform::WhatsApp => Icon::WhatsApp,
        Platform::Slack => Icon::Slack,
        Platform::Instagram => Icon::Instagram,
        Platform::Messenger => Icon::Messenger,
    }
}

/// Global keyboard shortcuts wired into `AppSpec::on_key`:
/// - `Shift+Cmd/Ctrl+B`: toggle collapsible sidebar (`rune-kit::shell::is_sidebar_toggle`)
/// - `Cmd/Ctrl+K`: focus the room search field
/// - `Ctrl+Tab` / skip-to-composer (`a11y::is_skip_composer`): focus the composer
/// - `Cmd/Ctrl+,`: toggle Settings screen
/// - `Escape`: dismiss overlays (quick reactions, emoji picker, in-chat search)
pub(crate) fn on_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if crate::media::handle_lightbox_key(s, ev) {
        return true;
    }
    if ev.key == Key::Escape {
        if s.media_ui.context_menu.take().is_some() {
            return true;
        }
        if s.quick_react_for.take().is_some() {
            return true;
        }
        if s.emoji_open {
            s.emoji_open = false;
            a11y::focus_overlay(false, "emoji-button", tx);
            return true;
        }
        if s.chat_search_open {
            s.chat_search_open = false;
            s.chat_search = rune::TextEdit::new("");
            return true;
        }
        if fold_expand(s.fold_view, FoldSignal::Back) != s.fold_view {
            fold_back(s);
            return true;
        }
    }
    // Alt+N: explicit Next-Unread activation only. Never timer/receipt/incoming.
    if ev.mods.alt
        && matches!(&ev.key, Key::Text(text) if text.eq_ignore_ascii_case("n"))
        && s.screen == Screen::Main
    {
        return crate::conversation::activate_next_unread(s);
    }
    if ev.is_command(',') {
        s.screen = if s.screen == Screen::Settings {
            Screen::Main
        } else {
            Screen::Settings
        };
        return true;
    }
    if s.screen == Screen::Main {
        if is_sidebar_toggle(ev) {
            s.sidebar_pane.toggle();
            return true;
        }
        if ev.is_command('k') && !ev.mods.alt && !ev.mods.shift {
            tx.focus("search-input", true);
            return true;
        }
        if a11y::is_skip_composer(&ev.key, &ev.mods) {
            tx.focus("composer", true);
            return true;
        }
    }
    false
}

pub(crate) fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let theme = theme_for(s, cx);
    let content = match s.screen {
        Screen::Main => main_view(s, cx, &theme),
        Screen::Welcome => welcome_view(s, cx, &theme),
        Screen::Settings => settings_view(s, cx, &theme),
    };
    let toasts = s.toasts.build(
        &theme.kit,
        |s: &mut Ui, id| s.toasts.dismiss(Some(id), s.toast_now),
        |s: &mut Ui, id, _msg| s.toasts.dismiss(Some(id), s.toast_now),
        |s: &mut Ui, inside| s.toasts.hover(inside, s.toast_now),
    );
    let mut overlays: Vec<El> = Vec::new();
    if let Some(lightbox) = crate::media::render_lightbox(s, cx, &theme) {
        overlays.push(lightbox);
    }
    crate::media::render_media_context_menu(s, &theme, &mut overlays);
    let base = window::backdrop(
        col()
            .key("root")
            .w_full()
            .h_full()
            .child(content)
            .child(toasts),
        theme.kit.c.bg_deep,
    );
    rune_kit::root(base, overlays)
}

pub(crate) fn main_view(s: &Ui, cx: &mut Cx<Ui>, theme: &AppTheme) -> El {
    let toolbar = main_toolbar(s, cx, theme);
    let mut main_content = col()
        .key("main-content")
        .w_full()
        .h_full()
        .min_h(0.0)
        .min_w(0.0);

    // Persistence failure notice: visible, never a silent downgrade.
    if let Some(error) = s.store_error.as_ref() {
        main_content = main_content.child(
            row()
                .key("store-error")
                .w_full()
                .h(30.0)
                .px(12.0)
                .gap(8.0)
                .center_y()
                .fill(theme.roles.danger_bg)
                .child(Icon::Error.element(14.0, theme.roles.danger))
                .child(
                    text(format!("Storage error: {error}"))
                        .font(theme.kit.ty.small_medium)
                        .color(theme.roles.danger)
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                ),
        );
    }

    main_content = main_content.child(
        row()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .min_w(0.0)
            .child(room_list(s, cx, theme))
            .child(el().w(1.0).h_full().fill(theme.kit.c.border_weak))
            .child(chat_area(s, cx, theme)),
    );

    let total_unread = s.app.total_unread(now_ms());
    SplitView::new(main_content)
        .sidebar(
            &s.sidebar_pane,
            |s: &mut Ui| &mut s.sidebar_pane,
            sidebar::platform_sidebar(s, theme),
        )
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .sidebar_padding(14.0, 10.0)
        .sidebar_toggle(
            SidebarToggle::new()
                .size(ControlSize::Regular)
                .past_lights(16.0)
                .edge(18.0)
                .gap(4.0)
                .in_header()
                .unread(total_unread > 0),
        )
        .pane_motion(
            PaneMotion::new()
                .spring(Spring::new(0.3, 0.0))
                .scale_with_width(480.0, 0.15, 0.3)
                .fade_tail(0.15),
        )
        .sidebar_peek(SidebarPeek::new())
        .reduced_motion(cx.is_reduced_motion())
        .build(&theme.kit)
}

fn main_toolbar(s: &Ui, cx: &mut Cx<Ui>, theme: &AppTheme) -> Toolbar {
    let mut tb = Toolbar::new();
    let caption_pad = cx.chrome_insets().trailing;

    let selected = s.selected.as_ref().and_then(|(platform, id)| {
        s.app
            .rooms()
            .find(|room| room.platform == *platform && room.id.as_str() == id.as_str())
    });

    if let Some(auth_platform) = auth_panel_for(s) {
        tb = tb.leading(
            row()
                .key("chat-header")
                .gap(8.0)
                .center_y()
                .shrink()
                .min_w(0.0)
                .child(platform_icon(auth_platform).element(18.0, theme::brand(auth_platform)))
                .child(
                    text(format!("{} — Sign in", platform_label(auth_platform)))
                        .font(theme.kit.ty.ui_medium)
                        .color(theme.kit.c.text_base)
                        .truncate(),
                ),
        );
    } else if let Some(room) = selected {
        let sync = s.app.sync_state(room.platform);
        let status = sidebar::displayed_platform_status(s, room.platform);
        let member_count = s
            .app
            .room(room.platform, &room.id)
            .map(|state| {
                let mut names = std::collections::BTreeSet::new();
                for message in state.messages() {
                    if let Some(name) = message.sender_name() {
                        names.insert(name.to_owned());
                    }
                }
                names.len().saturating_add(1)
            })
            .unwrap_or(0);
        let status_line = match status {
            PlatformStatus::UpToDate => platform_label(room.platform).to_owned(),
            PlatformStatus::Error => s
                .auth_error
                .clone()
                .unwrap_or_else(|| String::from("Sync stopped.")),
            _ => status_text(status, sync),
        };
        let typing_live = s.typing.as_ref().filter(|typing| {
            typing.platform == room.platform
                && typing.room.as_str() == room.id.as_str()
                && typing.until > now_ms()
        });
        let title = sidebar::room_title(s, room);
        let subtitle_el = if let Some(typing) = typing_live {
            let who = typing.name.clone().unwrap_or_else(|| room.name.clone());
            row()
                .gap(6.0)
                .center_y()
                .child(chat_fx::typing_indicator(&theme.kit))
                .child(
                    text(format!("{who} is typing"))
                        .font(theme.kit.ty.small)
                        .color(theme.roles.accent_text)
                        .truncate(),
                )
        } else {
            let sub = if member_count > 2 {
                format!("{member_count} members · {status_line}")
            } else {
                status_line
            };
            let color = if status == PlatformStatus::UpToDate {
                theme.kit.c.text_muted
            } else {
                status_color(status, &theme.roles, &theme.kit)
            };
            text(sub).font(theme.kit.ty.small).color(color).truncate()
        };

        let mut avatar = Avatar::new(&title)
            .platform(room.platform)
            .size(28.0)
            .dark(theme.dark);
        if status == PlatformStatus::UpToDate {
            avatar = avatar.online(theme.roles.success);
        }

        tb = tb.leading(
            row()
                .key("chat-header")
                .gap(10.0)
                .center_y()
                .shrink()
                .min_w(0.0)
                .child(avatar.build())
                .child(
                    col()
                        .key("chat-title")
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            row()
                                .gap(6.0)
                                .center_y()
                                .shrink()
                                .min_w(0.0)
                                .child(
                                    text(title)
                                        .font(theme.kit.ty.ui_medium)
                                        .color(theme.kit.c.text_base)
                                        .truncate()
                                        .shrink()
                                        .min_w(0.0),
                                )
                                .child(platform_badge(room.platform, theme)),
                        )
                        .child(subtitle_el),
                ),
        );

        let mute_key = (room.platform, room.id.clone());
        let muted = s
            .app
            .room(room.platform, &room.id)
            .is_some_and(|state| state.is_muted(now_ms()));

        tb = tb.trailing(
            IconButton::new(Icon::Search.glyph())
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::GhostMuted)
                .expanded(s.chat_search_open)
                .label("Search in conversation")
                .on_press(|s: &mut Ui| {
                    s.chat_search_open = !s.chat_search_open;
                })
                .build(&theme.kit)
                .key("chat-search-toggle"),
        );
        match status {
            PlatformStatus::Error => {
                tb = tb.trailing(retry_button(room.platform, theme));
            }
            PlatformStatus::HistoryMissing => {
                tb = tb.trailing(relink_button(theme));
            }
            _ if room.platform == Platform::Slack => {
                tb = tb.trailing(
                    crate::design::controls::button(
                        &theme.kit,
                        crate::design::controls::Kind::Ghost,
                        "Sign out",
                        crate::design::controls::Size::Sm,
                    )
                    .on_press(sign_out_slack)
                    .build(&theme.kit)
                    .key("slack-sign-out"),
                );
            }
            _ => {}
        }
        tb = tb.trailing(
            IconButton::new(if muted {
                Icon::Mute.glyph()
            } else {
                Icon::Unmute.glyph()
            })
            .control_size(ControlSize::Regular)
            .variant(IconButtonVariant::GhostMuted)
            .label(if muted { "Unmute" } else { "Mute" })
            .on_press(move |s: &mut Ui| toggle_room_mute(s, mute_key.clone()))
            .build(&theme.kit)
            .key("mute-room"),
        );
    } else {
        tb = tb.leading(
            row()
                .key("chat-header")
                .gap(8.0)
                .center_y()
                .child(
                    text("Select a room")
                        .font(theme.kit.ty.ui_medium)
                        .color(theme.kit.c.text_base),
                ),
        );
    }

    if caption_pad > 0.0 {
        tb = tb.trailing(el().w(caption_pad).h(1.0).a11y_hidden());
    }
    tb
}
