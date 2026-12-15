//! Main window shell: theme/motion/a11y resolution, Fold single-column
//! shell, minimal shipping titlebar, toast overlay, and keyboard shortcuts.

use std::time::Instant;

use chat_core::{FoldLayer, FoldView, Platform, ThemePreference, fold_escape_ladder_step};
use rune::tok;
use rune::{Color, Cx, El, Key, KeyEvent, TextEdit, Tx, col, el, row, text, text_input};
use rune_kit::shell::WindowTitlebar;
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit};

use crate::auth::welcome_view;
use crate::conversation::chat_area;
use crate::design::a11y;
use crate::design::icons::Icon;
use crate::design::motion::Motion;
use crate::design::theme::{self, Roles};
use crate::design::window;
use crate::design::window::FOLD_COLUMN_MAX;
use crate::room_list::{escape_search_step, room_list};
use crate::settings::settings_view;
use crate::{SEARCH_DEBOUNCE, Screen, Ui};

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
/// - `Cmd/Ctrl+K`: focus the titlebar search field (same field from any view)
/// - `Ctrl+Tab` / skip-to-composer (`a11y::is_skip_composer`): focus the composer
/// - `Cmd/Ctrl+,`: toggle Settings screen
/// - `Escape`: dismiss the top layer, then the two-step search return path
///   (return to the query, clear it, then fold), then nothing.
pub fn on_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if crate::media::handle_lightbox_key(s, ev) {
        return true;
    }
    // Item 20: Escape in Settings returns to the previous Main context.
    if ev.key == Key::Escape && s.screen == Screen::Settings {
        crate::settings::settings_back(s);
        return true;
    }
    if ev.key == Key::Escape && s.screen == Screen::Main {
        // Auth panel is the top layer: Back/Esc folds to Chats, never opens.
        if crate::conversation::auth_panel_for(s).is_some() {
            crate::auth::auth_back(s);
            return true;
        }
        // Item 19: the nested ladder. Top layer first: zoom-fit, lightbox
        // close, overlays, chat search, expanded conversation, query, clear.
        let lightbox_open = s.media_ui.lightbox.is_some();
        let zoomed = lightbox_open && s.media_ui.lightbox_zoom.owns_escape();
        let overlay_open = s.media_ui.context_menu.is_some()
            || s.quick_react_for.is_some()
            || s.emoji_open;
        let has_query = !s.search_query.is_empty() || !s.search.text.is_empty();
        match fold_escape_ladder_step(
            lightbox_open,
            zoomed,
            overlay_open,
            s.chat_search_open,
            s.fold_view == FoldView::Expanded,
            has_query,
        ) {
            FoldLayer::ZoomFit => {
                s.media_ui.lightbox_zoom.fit(tx);
                return true;
            }
            FoldLayer::Lightbox => {
                crate::media::clear_lightbox(s);
                return true;
            }
            FoldLayer::Overlay => {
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
                // Unreachable: overlay_open was computed from these three.
                return false;
            }
            FoldLayer::ChatSearch => {
                s.chat_search_open = false;
                s.chat_search = TextEdit::new("");
                return true;
            }
            FoldLayer::Fold | FoldLayer::ReturnQuery | FoldLayer::ClearQuery => {
                return escape_search_step(s);
            }
            FoldLayer::None => {}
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
        if s.screen == Screen::Settings {
            crate::settings::settings_back(s);
        } else {
            crate::settings::open_settings(s);
        }
        return true;
    }
    if s.screen == Screen::Main {
        if ev.is_command('k') && !ev.mods.alt && !ev.mods.shift {
            tx.focus("fold-search-input", true);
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
    let _ = window::fold_geometry_ok();
    // Item 18 (B3): centred single column, capped at FOLD_COLUMN_MAX (880).
    // Item 19 hook stays at `fold_body` below.
    let mut body = col()
        .key("fold-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .min_w(0.0);

    body = body.child(syncing_strip(s, theme));

    let _ = &s.sidebar_pane;

    // Persistence failure notice: visible, never a silent downgrade.
    if let Some(error) = s.store_error.as_ref() {
        body = body.child(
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

    body = body.child(fold_body(s, cx, theme));

    let column = col()
        .key("fold-column")
        .w_full()
        .max_w(FOLD_COLUMN_MAX)
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .child(fold_titlebar(s, cx, theme))
        .child(body);

    row()
        .key("fold-shell")
        .w_full()
        .h_full()
        .min_h(0.0)
        .min_w(0.0)
        .center()
        .child(column)
}

/// Item 19: Expanded mounts the in-place conversation here: the 72pt
/// identity bar (Back/Chats return), then `chat_area` (growing history,
/// 74pt composer, 68pt named Next row). In List the selected room's header
/// strip keeps the `chat-header` key (smoke hook) and names the provider
/// the row will open, per the identity line budget.
fn fold_body(s: &Ui, cx: &mut Cx<Ui>, theme: &AppTheme) -> El {
    match s.fold_view {
        FoldView::List => col()
            .key("fold-list")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(chat_header_strip(s, theme))
            .child(room_list(s, cx, theme)),
        FoldView::Expanded => {
            // Auth panels carry their own back bar; stacking the room
            // identity bar above them would double the header.
            if crate::conversation::auth_panel_for(s).is_some() {
                // chat_area wraps the panel with its own back bar.
                col()
                    .key("fold-expanded")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .child(chat_area(s, cx, theme))
            } else {
                col()
                    .key("fold-expanded")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .child(expanded_identity_bar(s, theme))
                    .child(chat_area(s, cx, theme))
            }
        }
    }
}

/// Item 19: the 72pt identity bar. Names the provider (never a bare room
/// name); Back/Chats folds back without opening anything.
fn expanded_identity_bar(s: &Ui, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let selected = s.selected.as_ref().and_then(|(platform, id)| {
        s.app
            .rooms()
            .find(|room| room.platform == *platform && room.id.as_str() == id.as_str())
    });
    let Some(room) = selected else {
        return row()
            .key("chat-header")
            .w_full()
            .h(window::FOLD_IDENTITY_H)
            .a11y_hidden();
    };
    let title = sidebar::room_title(s, room);
    row()
        .key("chat-header")
        .w_full()
        .h(window::FOLD_IDENTITY_H)
        .px(16.0)
        .gap(10.0)
        .center_y()
        .child(
            IconButton::new(Icon::ChevronLeft.glyph())
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::GhostMuted)
                .label("Chats")
                .help("Back to chats")
                .on_press(|s: &mut Ui| {
                    crate::conversation::fold_back(s);
                })
                .build(&theme.kit)
                .key("fold-back"),
        )
        .child(crate::design::avatar::Avatar::new(&title).platform(room.platform).size(44.0).dark(theme.dark).build())
        .child(
            col()
                .gap(1.0)
                .child(
                    text(title)
                        .font(theme.kit.ty.ui_medium)
                        .color(c.text_base)
                        .truncate(),
                )
                .child(sidebar::platform_status_line(s, theme, room.platform)),
        )
        .child(el().grow(1.0))
        .child(
            row()
                .key("chat-header-actions")
                .gap(4.0)
                .center_y(),
        )
}

/// The selected room's identity strip (Item 19 grows the full header here).
fn chat_header_strip(s: &Ui, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let selected = s.selected.as_ref().and_then(|(platform, id)| {
        s.app
            .rooms()
            .find(|room| room.platform == *platform && room.id.as_str() == id.as_str())
    });
    let Some(room) = selected else {
        return row()
            .key("chat-header")
            .w_full()
            .h(1.0)
            .a11y_hidden();
    };
    let title = sidebar::room_title(s, room);
    row()
        .key("chat-header")
        .w_full()
        .h(52.0)
        .px(16.0)
        .gap(10.0)
        .center_y()
        .child(crate::design::avatar::Avatar::new(&title).platform(room.platform).size(36.0).dark(theme.dark).build())
        .child(
            col()
                .gap(1.0)
                .child(
                    text(title)
                        .font(theme.kit.ty.ui_medium)
                        .color(c.text_base)
                        .truncate(),
                )
                .child(sidebar::platform_status_line(s, theme, room.platform)),
        )
        .child(el().grow(1.0))
        .child(
            row()
                .key("chat-header-actions")
                .gap(4.0)
                .center_y(),
        )
}

/// Item 18: minimal shipping titlebar. Native window controls are drawn by
/// the runtime over the trailing inset; this band carries only ChatMux
/// identity, the unified `Ctrl/Cmd+K` search field, and Settings.
fn fold_titlebar(s: &Ui, cx: &mut Cx<Ui>, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let band = WindowTitlebar::from_insets(cx.chrome_insets())
        .key("fold-titlebar")
        .fill(c.bg_deep)
        .leading(
            row()
                .gap(8.0)
                .center_y()
                .child(
                    text("ChatMux")
                        .font(theme.kit.ty.ui_medium)
                        .color(c.text_base),
                ),
        )
        .tabs(
            row()
                .w_full()
                .center_y()
                .child(el().grow(1.0))
                .child(
                    row()
                        .key("fold-search")
                        .center_y()
                        .w(320.0)
                        .h(30.0)
                        .px(10.0)
                        .gap(6.0)
                        .radius(theme.kit.radius.md)
                        .fill(c.layer_01)
                        .border(1.0, c.border_weak)
                        .child(Icon::Search.element(14.0, c.text_muted).a11y_hidden())
                        .child(
                            text_input(&s.search, theme.kit.ty.ui_compact)
                                .key("fold-search-input")
                                .single_line()
                                .grow(1.0)
                                .shrink()
                                .min_w(0.0)
                                .label("Search chats")
                                .placeholder("Search chats", c.text_faint)
                                .color(c.text_base)
                                .on_edit(|s: &mut Ui| {
                                    s.search_via_titlebar = true;
                                    s.search_due =
                                        Some(Instant::now() + SEARCH_DEBOUNCE);
                                    &mut s.search
                                })
                                .on_submit(|s: &mut Ui, _tx| {
                                    crate::room_list::run_search(s);
                                }),
                        )
                        .no_window_drag(),
                )
                .child(el().grow(1.0)),
        )
        .trailing(
            IconButton::new(Icon::Settings.glyph())
                .control_size(ControlSize::Regular)
                .variant(IconButtonVariant::GhostMuted)
                .label("Settings")
                .on_press(|s: &mut Ui| {
                    if s.screen == Screen::Settings {
                        crate::settings::settings_back(s);
                    } else {
                        crate::settings::open_settings(s);
                    }
                })
                .build(&theme.kit)
                .key("fold-settings"),
        );
    band.build(&theme.kit)
}

/// Item 18: busy platforms read with `Loader` under the titlebar. The old
/// sidebar's per-platform rows are gone; sync progress now lives in the
/// conversation header (Item 19) and Settings (Item 20).
fn syncing_strip(s: &Ui, theme: &AppTheme) -> El {
    let mut strip = row()
        .key("syncing-strip")
        .w_full()
        .px(14.0)
        .py(6.0)
        .gap(16.0)
        .center_y();
    let mut any = false;
    for platform in crate::ALL_PLATFORMS {
        let status = sidebar::displayed_platform_status(s, platform);
        if matches!(
            status,
            chat_core::PlatformStatus::Connecting | chat_core::PlatformStatus::Syncing
        ) {
            any = true;
            strip = strip.child(sidebar::platform_busy(s, theme, platform));
        }
    }
    if any { strip } else { el().key("syncing-strip") }
}
