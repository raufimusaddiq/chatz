//! Platform status helpers retained for the Fold shell. The sidebar itself
//! was removed in Item 18; account status and repair live in Settings and
//! the chat header (Item 19/20). Busy platforms read with `Loader`.

use chat_core::{Platform, PlatformStatus, Room, platform_status};
use rune::{El, el, row};
use rune_kit::Loader;

use crate::design::theme;
use crate::shell::{AppTheme, platform_icon};
use crate::{Ui, platform_label, status_color, status_text, status_tooltip};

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

/// Busy indicator for a syncing/connecting platform: `Loader`, not the
/// dot-matrix `Spinner` (docs/design/buttons-and-controls.md).
pub(crate) fn platform_busy(s: &Ui, theme: &AppTheme, platform: Platform) -> El {
    let status = displayed_platform_status(s, platform);
    let status_col = status_color(status, &theme.roles, &theme.kit);
    match status {
        PlatformStatus::Connecting | PlatformStatus::Syncing => Loader::new()
            .size(14.0)
            .color(status_col)
            .build(&theme.kit)
            .key(format!("status-{}", platform.as_str())),
        _ => el()
            .key(format!("status-{}", platform.as_str()))
            .size(7.0, 7.0)
            .radius(3.5)
            .fill(status_col),
    }
}

/// One line of platform status for the conversation header.
pub(crate) fn platform_status_line(s: &Ui, theme: &AppTheme, platform: Platform) -> El {
    let sync = s.app.sync_state(platform);
    let status = displayed_platform_status(s, platform);
    row()
        .key(format!("platform-status-{}", platform.as_str()))
        .gap(6.0)
        .center_y()
        .help(status_tooltip(platform, status, sync))
        .child(platform_busy(s, theme, platform))
        .child(platform_icon(platform).element(14.0, theme::brand(platform)).a11y_hidden())
        .child(
            rune::text(format!(
                "{} · {}",
                platform_label(platform),
                status_text(status, sync)
            ))
            .font(theme.kit.ty.small)
            .color(status_color(status, &theme.roles, &theme.kit)),
        )
}
