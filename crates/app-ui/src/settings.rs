//! Settings screen, account removal, and local settings persistence helpers.

use std::path::Path;

use chat_core::{
    AppAction, AuthState, FoldView, MediaKind, MediaService, Platform, Settings, Store, StoreJob,
    ThemePreference, WhatsAppBackend, account_action_rank, auto_download_allowed, format_file_size,
    media_slider_thumb_diameter, seed_purge_needed, settings_backend_switch, settings_returns,
    whatsapp_backend_selection,
};
use rune::tok::{self, motion};
use rune::{Color, Cx, Drag, El, Key, Phase, ScrollSpec, Spring, col, el, row, text};
use rune_kit::shell::Page;
use rune_kit::{ControlSize, SegmentedControl, Switch};

use crate::auth::{begin_sign_in, relink_button, retry_button, sign_out_platform};
use crate::design::a11y;
use crate::design::controls::{self, Kind, Size};
use crate::design::feedback::{ToastKind, ToastSpec};
use crate::design::icons::Icon;
use crate::design::theme;
use crate::shell::sidebar::displayed_platform_status;
use crate::shell::{AppTheme, platform_icon};
use crate::{
    ALL_PLATFORMS, JobPlaced, PendingJob, Screen, Ui, held_job_platform, platform_label,
    prune_buffered_events, queue_job,
};

const ZOOM_PRESETS: [(u16, &str); 4] = [(90, "90%"), (100, "100%"), (115, "115%"), (130, "130%")];

fn theme_index(pref: ThemePreference) -> usize {
    match pref {
        ThemePreference::System => 0,
        ThemePreference::Light => 1,
        ThemePreference::Dark => 2,
    }
}

fn theme_from_index(idx: usize) -> ThemePreference {
    match idx {
        1 => ThemePreference::Light,
        2 => ThemePreference::Dark,
        _ => ThemePreference::System,
    }
}

fn zoom_index(zoom: u16) -> usize {
    let clamped = a11y::clamp_zoom(zoom);
    ZOOM_PRESETS
        .iter()
        .position(|(pct, _)| *pct == clamped)
        .unwrap_or(1)
}

/// Item 20: open Settings as a single calm surface, remembering the exact
/// Main context (view + selection) so Back/Esc restore it verbatim. The
/// `settings_*` laws are tagged on the chat-core mirror.
pub(crate) fn open_settings(s: &mut Ui) {
    if s.screen != Screen::Settings {
        let (_kept, _opens) = settings_returns(s.fold_view == FoldView::Expanded, s.selected.is_some());
        s.settings_return = Some((s.fold_view, s.selected.clone()));
        s.screen = Screen::Settings;
    }
}

/// Item 20: Back/Esc leave Settings for the remembered context. No room is
/// opened: view, selection and unread are restored exactly as left.
pub(crate) fn settings_back(s: &mut Ui) {
    if let Some((view, selected)) = s.settings_return.take() {
        let (kept_view, opens) = settings_returns(view == FoldView::Expanded, selected.is_some());
        debug_assert!(!opens);
        s.fold_view = if kept_view { FoldView::Expanded } else { FoldView::List };
        s.selected = selected;
    }
    s.screen = Screen::Main;
}

pub(crate) fn settings_view(s: &Ui, cx: &mut Cx<Ui>, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let body = col()
        .key("settings-body")
        .w_full()
        .max_w(680.0)
        .gap(18.0)
        .child(appearance_card(s, theme))
        .child(motion_card(s, theme))
        .child(accounts_card(s, theme))
        .child(notifications_card(s, theme))
        .child(media_card(s, theme))
        .child(general_card(s, theme))
        .child(data_card(s, theme))
        .child(about_card(theme));

    let scroll = col()
        .key("settings-scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(16.0)
        .child(
            row()
                .w_full()
                .px(20.0)
                .py(20.0)
                .child(el().grow(1.0))
                .child(body)
                .child(el().grow(1.0)),
        );

    let back = controls::button(&theme.kit, Kind::Ghost, "Back", Size::Sm)
        .icon(Icon::ChevronLeft.glyph())
        .on_press(settings_back)
        .build(&theme.kit)
        .key("settings-back");

    let mut page = Page::new(scroll)
        .title("Settings")
        .leading(back)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel();
    if cx.chrome_insets().trailing > 0.0 {
        page = page.trailing(el().w(cx.chrome_insets().trailing).h(1.0).a11y_hidden());
    }

    el().key("settings-screen")
        .w_full()
        .h_full()
        .fill(c.bg_deep)
        .child(page.build(&theme.kit))
}

fn section_card(key: &'static str, title: &'static str, rows: Vec<El>, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let mut card = col()
        .w_full()
        .radius(theme.kit.radius.lg)
        .fill(c.layer_01)
        .border(1.0, c.border_weak);
    let total = rows.len();
    for (idx, item) in rows.into_iter().enumerate() {
        card = card.child(item);
        if idx + 1 < total {
            card = card.child(
                row()
                    .w_full()
                    .px(14.0)
                    .child(el().w_full().h(1.0).fill(c.border_weak)),
            );
        }
    }
    col()
        .key(key)
        .w_full()
        .gap(6.0)
        .child(
            row().px(4.0).child(
                text(title)
                    .font(theme.kit.ty.small_medium)
                    .color(c.text_muted),
            ),
        )
        .child(card)
}

fn setting_row(key: &str, title: &str, hint: Option<&str>, control: El, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let mut labels = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(2.0)
        .child(text(title.to_owned()).font(theme.kit.ty.ui).color(c.text_base));
    if let Some(hint) = hint {
        labels = labels.child(
            text(hint.to_owned())
                .font(theme.kit.ty.small)
                .color(c.text_muted)
                .wrap(),
        );
    }
    row()
        .key(key.to_owned())
        .w_full()
        .min_h(44.0)
        .px(14.0)
        .py(8.0)
        .gap(12.0)
        .center_y()
        .child(labels)
        .child(control)
}

fn appearance_card(s: &Ui, theme: &AppTheme) -> El {
    let theme_picker = SegmentedControl::new(&["Auto", "Light", "Dark"], Some(theme_index(s.settings.theme)))
        .fit()
        .label("Theme")
        .on_pick(|s: &mut Ui, idx, tx| {
            s.settings.theme = theme_from_index(idx);
            tx.color_motion(motion::CALM);
            save_settings(s);
        })
        .build(&theme.kit)
        .key("settings-theme");

    let zoom_labels: Vec<&str> = ZOOM_PRESETS.iter().map(|(_, label)| *label).collect();
    let zoom_picker = SegmentedControl::new(&zoom_labels, Some(zoom_index(s.settings.text_zoom)))
        .fit()
        .label("Text size")
        .on_pick(|s: &mut Ui, idx, _tx| {
            if let Some((pct, _)) = ZOOM_PRESETS.get(idx) {
                s.settings.text_zoom = a11y::clamp_zoom(*pct);
                save_settings(s);
            }
        })
        .build(&theme.kit)
        .key("settings-zoom");

    section_card(
        "settings-appearance",
        "Appearance",
        vec![
            setting_row(
                "settings-row-theme",
                "Theme",
                Some("Follow system appearance or force Light / Dark."),
                theme_picker,
                theme,
            ),
            setting_row(
                "settings-row-accent",
                "Accent colour",
                Some("Highlights active selections, send controls, and focus rings."),
                accent_swatches(s.settings.accent, theme),
                theme,
            ),
            setting_row(
                "settings-row-zoom",
                "Text size",
                Some("Scale UI labels and message text cleanly."),
                zoom_picker,
                theme,
            ),
        ],
        theme,
    )
}

fn accent_swatches(current: u8, theme: &AppTheme) -> El {
    let selected = usize::from(current).min(5);
    let (d, gap, ring_w) = (18.0, 10.0, 2.0);
    let ring = d + 2.0 * (ring_w + 2.0);
    let mut r = row()
        .key("settings-accent-swatches")
        .role("radiogroup")
        .label("Accent colour")
        .gap(gap)
        .center_y()
        .motion(motion::SNAPPY);
    r = r.child(
        el().key("accent-ring")
            .size(ring, ring)
            .absolute(
                selected as f32 * (d + gap) - (ring - d) / 2.0,
                -(ring - d) / 2.0,
            )
            .radius(ring / 2.0)
            .border(ring_w, theme.accent)
            .lead(Spring::new(0.22, 0.0), Spring::new(0.28, 0.0))
            .a11y_hidden(),
    );
    for i in 0..6 {
        let name = tok::ACCENT_NAMES.get(i).copied().unwrap_or("Accent");
        let idx = u8::try_from(i).unwrap_or(0);
        r = r.child(
            el().key(format!("accent-swatch-{i}"))
                .role("radio")
                .label(name)
                .checked(i == selected)
                .focusable(true)
                .size(d, d)
                .radius(d / 2.0)
                .fill(tok::accent(i, theme.dark))
                .border(
                    1.0,
                    Color::BLACK.alpha(if theme.dark { 0.0 } else { 0.08 }),
                )
                .on_press_tx(move |s: &mut Ui, tx| {
                    s.settings.accent = idx;
                    tx.color_motion(motion::CALM);
                    save_settings(s);
                }),
        );
    }
    r
}

fn motion_card(s: &Ui, theme: &AppTheme) -> El {
    section_card(
        "settings-motion",
        "Motion",
        vec![setting_toggle(
            "settings-toggle-reduce-motion",
            "Reduce motion",
            "Replace sliding and spring animations with short fades.",
            s.settings.reduce_motion,
            theme,
            toggle_reduce_motion,
        )],
        theme,
    )
}

fn accounts_card(s: &Ui, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let mut rows = Vec::new();
    for platform in ALL_PLATFORMS {
        let connected = s.app.auth_state(platform) == AuthState::Connected;
        // Item 20: status is derived from the slot (the sidebar's old status
        // rows live here now), and repair is offered beside the account.
        let status = account_status_text(s, platform, connected);
        rows.push(
            row()
                .key(format!("settings-account-{}", platform.as_str()))
                .w_full()
                .min_h(52.0)
                .px(14.0)
                .py(8.0)
                .gap(12.0)
                .center_y()
                .child(
                    platform_icon(platform)
                        .element(18.0, theme::brand(platform))
                        .a11y_hidden(),
                )
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(platform_label(platform))
                                .font(theme.kit.ty.ui_medium)
                                .color(c.text_base),
                        )
                        .child(
                            text(status.to_owned())
                                .font(theme.kit.ty.small)
                                .color(c.text_muted),
                        ),
                )
                .child(
                    controls::button(&theme.kit, Kind::Secondary, "Remove data", Size::Sm)
                        .on_press(move |s: &mut Ui| s.purge_confirm = Some(platform))
                        .build(&theme.kit)
                        .key(format!("settings-remove-{}", platform.as_str())),
                )
                .child(account_repair_control(s, platform, theme))
                .child(
                    controls::button(
                        &theme.kit,
                        if account_action_rank(connected) == 1 { Kind::Secondary } else { Kind::Primary },
                        if account_action_rank(connected) == 1 { "Sign out" } else { "Sign in" },
                        Size::Sm,
                    )
                    .on_press(move |s: &mut Ui| {
                        if s.app.auth_state(platform) == AuthState::Connected {
                            sign_out_platform(s, platform);
                        } else {
                            s.settings_return = None;
                            begin_sign_in(s, platform);
                        }
                    })
                    .build(&theme.kit)
                    .key(format!("settings-action-{}", platform.as_str())),
                ),
        );
        if s.purge_confirm == Some(platform) {
            rows.push(
                row()
                    .key(format!("settings-confirm-{}", platform.as_str()))
                    .w_full()
                    .px(14.0)
                    .py(10.0)
                    .gap(10.0)
                    .center_y()
                    .fill(theme.roles.danger_bg)
                    .child(Icon::Error.element(15.0, theme.roles.danger))
                    .child(
                        text(format!(
                            "Delete every {} room and message on this device?",
                            platform_label(platform)
                        ))
                        .font(theme.kit.ty.small)
                        .color(theme.roles.danger)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                    )
                    .child(
                        controls::button(&theme.kit, Kind::Danger, "Delete", Size::Sm)
                            .on_press(move |s: &mut Ui| remove_platform_data(s, platform))
                            .build(&theme.kit)
                            .key(format!("settings-confirm-delete-{}", platform.as_str())),
                    )
                    .child(
                        controls::button(&theme.kit, Kind::Secondary, "Cancel", Size::Sm)
                            .on_press(|s: &mut Ui| s.purge_confirm = None)
                            .build(&theme.kit)
                            .key(format!("settings-confirm-cancel-{}", platform.as_str())),
                    ),
            );
        }
    }
    section_card("settings-accounts", "Accounts", rows, theme)
}

/// Item 20: the migrated account status line. The missed-history WhatsApp
/// state reads distinctly and never as "Up to date".
fn account_status_text(s: &Ui, platform: Platform, connected: bool) -> String {
    use chat_core::PlatformStatus;
    let sync = s.app.sync_state(platform);
    let status = displayed_platform_status(s, platform);
    match status {
        PlatformStatus::HistoryMissing => {
            String::from("Linked — history not imported. Re-link to import it.")
        }
        PlatformStatus::Error => crate::status_text(status, sync),
        _ if connected => {
            let label = crate::status_text(status, sync);
            format!("Signed in on this device · {label}")
        }
        _ => String::from("Not signed in"),
    }
}

/// Item 20: local repair beside the affected account — Retry for a stopped
/// platform, Re-link for linked WhatsApp with missed history. Healthy and
/// signed-out accounts keep a hidden slot so rows never jump.
fn account_repair_control(s: &Ui, platform: Platform, theme: &AppTheme) -> El {
    use chat_core::PlatformStatus;
    match displayed_platform_status(s, platform) {
        PlatformStatus::HistoryMissing => relink_button(theme),
        PlatformStatus::Error => retry_button(platform, theme),
        _ => el().a11y_hidden(),
    }
}

fn notifications_card(s: &Ui, theme: &AppTheme) -> El {
    section_card(
        "settings-notifications",
        "Notifications",
        vec![
            setting_toggle(
                "settings-toggle-notifications",
                "Desktop notifications",
                "Show a native toast for new messages.",
                s.settings.notifications,
                theme,
                toggle_notifications,
            ),
            setting_toggle(
                "settings-toggle-previews",
                "Message previews",
                "Off shows the sender only, never the message body.",
                s.settings.previews,
                theme,
                toggle_previews,
            ),
        ],
        theme,
    )
}

const CACHE_MIN_MB: u64 = 128;
const CACHE_MAX_MB: u64 = 4096;
const CACHE_STEP_MB: u64 = 128;

fn media_card(s: &Ui, theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    let limit_mb = s.media_settings.cache_limit_mb.clamp(CACHE_MIN_MB, CACHE_MAX_MB);
    let frac = ((limit_mb - CACHE_MIN_MB) as f32 / (CACHE_MAX_MB - CACHE_MIN_MB) as f32).clamp(0.0, 1.0);
    let used_bytes = s.media.as_ref().map_or(0, MediaService::cache_used_bytes);
    let cap_label = format_file_size(limit_mb.saturating_mul(1024 * 1024));
    let used_label = format_file_size(used_bytes);

    let slider = row()
        .key("settings-media-cache-slider")
        .role("slider")
        .label("Media cache limit")
        .focusable(true)
        .range_value(limit_mb as f64, CACHE_MIN_MB as f64, CACHE_MAX_MB as f64)
        .w(210.0)
        .gap(10.0)
        .center_y()
        .child(
            row()
                .grow(1.0)
                .h(20.0)
                .center_y()
                .on_drag(|s: &mut Ui, drag: &mut Drag, _tx| {
                    if matches!(drag.phase, Phase::Down | Phase::Move | Phase::Up)
                        && !drag.cancelled()
                    {
                        let t = (drag.x / drag.w.max(1.0)).clamp(0.0, 1.0);
                        let raw = CACHE_MIN_MB as f32
                            + t * (CACHE_MAX_MB - CACHE_MIN_MB) as f32;
                        let stepped = ((raw / CACHE_STEP_MB as f32).round() as u64)
                            .saturating_mul(CACHE_STEP_MB)
                            .clamp(CACHE_MIN_MB, CACHE_MAX_MB);
                        set_cache_limit_mb(s, stepped);
                    }
                })
                .child(
                    row()
                        .w_full()
                        .h(6.0)
                        .center_y()
                        .child(
                            el().key("settings-media-cache-thumb")
                                .size(media_slider_thumb_diameter(), media_slider_thumb_diameter())
                                .radius(media_slider_thumb_diameter() / 2.0)
                                .fill(theme.accent)
                                .border(1.0, c.border_weak)
                                .absolute((frac * 160.0) - 8.0, -5.0)
                                .a11y_hidden(),
                        )
                        .child(
                            row()
                                .w_full()
                                .h(6.0)
                                .radius(3.0)
                                .fill(c.layer_02)
                                .border(1.0, c.border_weak)
                                .clip_rounded(3.0)
                                .child(
                                    el().h_full()
                                        .w_frac(frac)
                                        .fill(theme.accent)
                                        .radius(3.0),
                                ),
                        ),
                ),
        )
        .child(
            text(cap_label)
                .font(theme.kit.ty.small_medium)
                .color(c.text_base)
                .min_w(58.0),
        )
        .on_key(|s: &mut Ui, ev, _tx| {
            let current = s.media_settings.cache_limit_mb.clamp(CACHE_MIN_MB, CACHE_MAX_MB);
            match ev.key {
                Key::Left => {
                    set_cache_limit_mb(s, current.saturating_sub(CACHE_STEP_MB).max(CACHE_MIN_MB));
                    true
                }
                Key::Right => {
                    set_cache_limit_mb(s, current.saturating_add(CACHE_STEP_MB).min(CACHE_MAX_MB));
                    true
                }
                _ => false,
            }
        });

    let mut rows = vec![
        setting_row(
            "settings-row-media-cache-limit",
            "Media cache limit",
            Some("Maximum disk space for cached photos, videos, and files (default 1.0 GB)."),
            slider,
            theme,
        ),
        setting_row(
            "settings-row-media-cache-clear",
            "Cached media",
            Some(&format!("Currently using {used_label} on disk.")),
            controls::button(&theme.kit, Kind::Secondary, "Clear media cache", Size::Sm)
                .on_press(clear_media_cache)
                .build(&theme.kit)
                .key("settings-clear-media-cache"),
            theme,
        ),
        setting_toggle(
            "settings-autodl-images",
            "Auto-download images",
            "Download inline photos and stickers automatically.",
            s.media_settings.autodownload_images,
            theme,
            toggle_autodl_images,
        ),
        setting_toggle(
            "settings-autodl-video",
            "Auto-download videos",
            "Download video attachments without clicking play first.",
            s.media_settings.autodownload_video,
            theme,
            toggle_autodl_video,
        ),
        setting_toggle(
            "settings-autodl-files",
            "Auto-download files & voice notes",
            "Download documents, audio, and voice clips automatically.",
            s.media_settings.autodownload_files,
            theme,
            toggle_autodl_files,
        ),
    ];

    for (idx, platform) in ALL_PLATFORMS.iter().copied().enumerate() {
        let override_idx = match s.media_settings.autodownload_override(platform) {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        let default_img = auto_download_allowed(MediaKind::Image, platform, &s.media_settings);
        let hint = if override_idx == 0 {
            if default_img {
                "Following global defaults (images on)"
            } else {
                "Following global defaults (images off)"
            }
        } else if override_idx == 1 {
            "Always auto-download media on this platform"
        } else {
            "Never auto-download media on this platform"
        };
        let picker = SegmentedControl::new(&["Default", "On", "Off"], Some(override_idx))
            .fit()
            .label(format!("{} auto-download", platform_label(platform)))
            .on_pick(move |s: &mut Ui, pick, _tx| {
                if let Some(slot) = s.media_settings.autodownload_overrides.get_mut(idx) {
                    *slot = match pick {
                        1 => Some(true),
                        2 => Some(false),
                        _ => None,
                    };
                    save_media_settings(s);
                }
            })
            .build(&theme.kit)
            .key(format!("settings-autodl-{}", platform.as_str()));
        rows.push(setting_row(
            &format!("settings-row-autodl-{}", platform.as_str()),
            &format!("{} media", platform_label(platform)),
            Some(hint),
            picker,
            theme,
        ));
    }

    section_card("settings-media", "Media & storage", rows, theme)
}

fn set_cache_limit_mb(s: &mut Ui, mb: u64) {
    let mb = mb.clamp(CACHE_MIN_MB, CACHE_MAX_MB);
    if s.media_settings.cache_limit_mb == mb {
        return;
    }
    s.media_settings.cache_limit_mb = mb;
    if let Some(service) = s.media.as_ref()
        && let Err(error) = service.set_cache_cap(s.media_settings.cache_limit_bytes())
    {
        s.store_error = Some(format!("media cache update failed: {error}"));
    }
    save_media_settings(s);
}

fn clear_media_cache(s: &mut Ui) {
    if let Some(service) = s.media.as_ref() {
        match service.clear_cache() {
            Ok(removed) => {
                s.media_ui.clear_cached_handles();
                s.toasts.show(
                    ToastSpec::new(ToastKind::Success, "Cleared media cache")
                        .description(format!("Removed {removed} cached items.")),
                    s.toast_now,
                );
            }
            Err(error) => {
                s.toasts.show(
                    ToastSpec::new(ToastKind::Error, format!("Clear cache failed: {error}")),
                    s.toast_now,
                );
            }
        }
    } else {
        s.media_ui.clear_cached_handles();
    }
}

fn save_media_settings(s: &mut Ui) {
    if let Err(error) = s.media_settings.save(&s.media_settings_path) {
        s.store_error = Some(format!("media settings save failed: {error}"));
    }
}

fn toggle_autodl_images(s: &mut Ui) {
    s.media_settings.autodownload_images = !s.media_settings.autodownload_images;
    save_media_settings(s);
}

fn toggle_autodl_video(s: &mut Ui) {
    s.media_settings.autodownload_video = !s.media_settings.autodownload_video;
    save_media_settings(s);
}

fn toggle_autodl_files(s: &mut Ui) {
    s.media_settings.autodownload_files = !s.media_settings.autodownload_files;
    save_media_settings(s);
}

fn general_card(s: &Ui, theme: &AppTheme) -> El {
    section_card(
        "settings-general",
        "General",
        vec![
            setting_toggle(
                "settings-toggle-start-minimized",
                "Start minimized to tray",
                "Open without a window; use the tray icon to show ChatMux.",
                s.settings.start_minimized,
                theme,
                toggle_start_minimized,
            ),
            whatsapp_backend_row(s, theme),
        ],
        theme,
    )
}

/// T-12: WhatsApp backend visibility and fallback switch. The picker edits the
/// stored setting (persisted via `save_settings`); the hint shows the backend
/// actually resolved for this run — the same `whatsapp_backend_selection`
/// startup uses — including when `CHATMUX_WHATSAPP_BACKEND` overrides it.
fn whatsapp_backend_row(s: &Ui, theme: &AppTheme) -> El {
    let env_override = std::env::var("CHATMUX_WHATSAPP_BACKEND").ok();
    let active = whatsapp_backend_selection(env_override.as_deref(), s.settings.whatsapp_backend);
    let active_label = match active {
        WhatsAppBackend::Native => "Native whatsapp-rust",
        WhatsAppBackend::Sidecar => "Legacy Go sidecar (whatsmeow)",
    };
    let restart_note =
        "A switch applies after restart; each backend keeps its own link, so switching may need a QR re-link.";
    let hint = match env_override.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => format!(
            "Active: {active_label}. CHATMUX_WHATSAPP_BACKEND={raw} overrides the saved choice. {restart_note}"
        ),
        _ => format!("Active: {active_label}. {restart_note}"),
    };
    let stored_index = match s.settings.whatsapp_backend {
        WhatsAppBackend::Sidecar => 0,
        WhatsAppBackend::Native => 1,
    };
    let picker = SegmentedControl::new(&["Native", "Legacy sidecar"], Some(stored_index))
        .fit()
        .label("WhatsApp backend")
        .on_pick(move |s: &mut Ui, idx, _tx| {
            let picked = if idx == 0 {
                WhatsAppBackend::Sidecar
            } else {
                WhatsAppBackend::Native
            };
            s.settings.whatsapp_backend = settings_backend_switch(
                env_override.as_deref(),
                s.settings.whatsapp_backend,
                picked,
            );
            save_settings(s);
        })
        .build(&theme.kit)
        .key("settings-wa-backend");
    setting_row("settings-row-wa-backend", "WhatsApp backend", Some(&hint), picker, theme)
}

fn data_card(s: &Ui, theme: &AppTheme) -> El {
    section_card(
        "settings-data",
        "Data location",
        vec![
            data_path_row(
                "settings-open-app-folder",
                "App data (settings, database, Telegram session, WhatsApp wa-native.sqlite)",
                &s.data_dir,
                theme,
                open_data_folder,
            ),
            data_path_row(
                "settings-open-sidecar-folder",
                "Sidecar data (Instagram, Messenger, WhatsApp sidecar fallback)",
                &s.sidecar_dir,
                theme,
                open_sidecar_folder,
            ),
            data_path_row(
                "settings-open-logs-folder",
                "Logs (sidecar + provider/sync events)",
                &s.sidecar_dir.join("logs"),
                theme,
                open_logs_folder,
            ),
        ],
        theme,
    )
}

fn about_card(theme: &AppTheme) -> El {
    let c = &theme.kit.c;
    section_card(
        "settings-about",
        "About",
        vec![
            setting_row(
                "settings-version",
                "Version",
                None,
                text(format!("ChatMux {}", env!("CARGO_PKG_VERSION")))
                    .font(theme.kit.ty.small_medium)
                    .color(c.text_muted),
                theme,
            ),
            setting_row(
                "settings-laws",
                "Verified state laws",
                Some("Formally proved in spec/LAWS.bend and mirrored 1-to-1 in Rust."),
                text(format!("Laws proven: {}", laws_proven()))
                    .font(theme.kit.ty.small_medium)
                    .color(theme.roles.accent_text),
                theme,
            ),
        ],
        theme,
    )
}

fn setting_toggle(
    key: &'static str,
    title: &'static str,
    hint: &'static str,
    value: bool,
    theme: &AppTheme,
    action: fn(&mut Ui),
) -> El {
    let switch = Switch::new(value)
        .label(title)
        .hide_label()
        .control_size(ControlSize::Regular)
        .on_toggle(action)
        .build(&theme.kit)
        .key(format!("{key}-value"));
    setting_row(key, title, Some(hint), switch, theme)
}

/// Settings > Remove data: purge that platform's SQLite rows (transaction, FTS
/// included), sign it out, then clear its rooms/messages/unread in the model.
fn remove_platform_data(s: &mut Ui, platform: Platform) {
    // T-36 FIX (round 2): purge end to end — drop this platform's held jobs
    // and buffered provider events first, so nothing re-inserts rows after
    // the purge job (store_purge_after_queue covers queued, held and
    // buffered work).
    s.pending_jobs
        .retain(|job| held_job_platform(job) != platform);
    prune_buffered_events(s, platform);
    // The purge is a writer job, ordered behind every job queued before it:
    // nothing of that platform survives. A gone worker or a full overflow
    // buffer settles it synchronously.
    match queue_job(s, || StoreJob::Purge(platform)) {
        JobPlaced::Queued => {}
        JobPlaced::Held => s.pending_jobs.push_back(PendingJob::Purge(platform)),
        JobPlaced::SyncNow => {
            if let Some(store) = s.store.as_ref()
                && let Err(error) = store.purge_platform(platform)
            {
                s.store_error = Some(format!("remove data failed: {error}"));
                s.purge_confirm = None;
                return;
            }
        }
    }
    sign_out_platform(s, platform);
    s.app.reduce(AppAction::PlatformPurged { platform });
    s.avatar_paths.retain(|(p, _), _| *p != platform);
    s.avatar_inflight
        .retain(|_, owner| owner.platform != platform);
    if platform == Platform::WhatsApp {
        s.wa_avatar_queried.clear();
    }
    if s.selected.as_ref().is_some_and(|(p, _)| *p == platform) {
        s.selected = None;
    }
    s.purge_confirm = None;
    s.screen = Screen::Settings;
}

pub(crate) fn save_settings(s: &mut Ui) {
    if let Err(error) = s.settings.save(&s.settings_path) {
        s.store_error = Some(format!("settings save failed: {error}"));
    }
}

/// T-26: a release build deletes the demo seed's cached rows once, so an
/// install that ever ran a demo build cannot show fake chats. The
/// `demo_purged` flag records success, so later starts skip the work; debug
/// builds keep their data so the smoke screenshots stay reproducible.
pub(crate) fn purge_demo_rows(store: &Store, settings: &mut Settings, settings_path: &Path) {
    if !seed_purge_needed(settings.demo_purged, cfg!(debug_assertions)) {
        return;
    }
    match store.purge_demo_rows() {
        Ok(removed) => {
            settings.demo_purged = true;
            if let Err(error) = settings.save(settings_path) {
                // Not fatal: the purge is idempotent, so the next start retries.
                eprintln!("chatmux: could not record demo cleanup: {error}");
            }
            if removed > 0 {
                eprintln!("chatmux: removed {removed} demo rows");
            }
        }
        Err(error) => eprintln!("chatmux: demo row cleanup failed: {error}"),
    }
}

fn toggle_reduce_motion(s: &mut Ui) {
    s.settings.reduce_motion = !s.settings.reduce_motion;
    save_settings(s);
}

fn toggle_notifications(s: &mut Ui) {
    s.settings.notifications = !s.settings.notifications;
    save_settings(s);
}

fn toggle_previews(s: &mut Ui) {
    s.settings.previews = !s.settings.previews;
    save_settings(s);
}

fn toggle_start_minimized(s: &mut Ui) {
    s.settings.start_minimized = !s.settings.start_minimized;
    save_settings(s);
}

fn open_data_folder(s: &mut Ui) {
    let path = s.data_dir.clone();
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn open_sidecar_folder(s: &mut Ui) {
    let path = s.sidecar_dir.clone();
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn open_logs_folder(s: &mut Ui) {
    let path = s.sidecar_dir.join("logs");
    if let Err(error) = std::fs::create_dir_all(&path) {
        s.store_error = Some(format!("cannot create {}: {error}", path.display()));
        return;
    }
    let _ = open_path(&path);
}

fn data_path_row(
    key: &'static str,
    label: &'static str,
    path: &Path,
    theme: &AppTheme,
    action: fn(&mut Ui),
) -> El {
    let c = &theme.kit.c;
    row()
        .key(key)
        .w_full()
        .min_h(44.0)
        .px(14.0)
        .py(8.0)
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text(label).font(theme.kit.ty.ui).color(c.text_base))
                .child(
                    text(path.display().to_string())
                        .font(theme.kit.ty.small)
                        .color(c.text_muted)
                        .truncate(),
                ),
        )
        .child(
            controls::button(&theme.kit, Kind::Secondary, "Open", Size::Sm)
                .icon(Icon::Logs.glyph())
                .on_press(action)
                .build(&theme.kit)
                .key(format!("{key}-open")),
        )
}

fn open_path(path: &Path) -> std::io::Result<()> {
    let mut command = if cfg!(windows) {
        std::process::Command::new("explorer")
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    command.arg(path).spawn().map(|_| ())
}

/// Number of declared laws, read from the spec at build time. Every one has a
/// proof in `spec/PROOF.bend`; the gate fails if any is missing.
fn laws_proven() -> usize {
    include_str!("../../../spec/LAWS.bend")
        .lines()
        .filter(|line| line.trim_start().starts_with("law "))
        .count()
}
