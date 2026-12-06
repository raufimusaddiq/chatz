//! T-44: accessibility and keyboard focus — the parts of Rune's own a11y the
//! app builds on, plus the small pure helpers the real screens will share:
//! a focus-visible ring from the kit's tokens, roving focus for lists, a
//! focus trap for overlays, accessible row names, text zoom and high-contrast
//! detection. Rationale, sources and screenshots: `docs/design/a11y.md`.
//!
//! Isolation: new files only under `design/`; the real screens adopt these in
//! a later ticket (T-37 theme / T-40 controls / T-39 motion swap points are
//! noted in the design note).

use chat_core::compact_badge_label;
use rune::{Color, Cx, El, Key, KeyEvent, Mods, TextStyle, Tx};

/// The keyboard focus ring: 2 pt wide at a +2 pt offset, the kit's own control
/// ring (rune-kit `controls` draw theirs with `focus_ring_state(_, 2.0, 2.0)`).
pub const RING_WIDTH: f32 = 2.0;
pub const RING_OFFSET: f32 = 2.0;

/// The Settings text-zoom band, in percent.
pub const ZOOM_MIN: u16 = 90;
pub const ZOOM_MAX: u16 = 150;

// ---------------------------------------------------------------------------
// Roving focus for lists (room list, message list)
// ---------------------------------------------------------------------------

/// One vertical list-key step. Rune-kit's `list_nav::NavStep` is `pub(crate)`
/// there, so its semantics are mirrored here (rune-kit list_nav.rs:22-50).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavStep {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// The list key a focused list answers with, or `None` when the key belongs
/// to something else. Modifier guards mirror rune-kit's `allows_list_mods`
/// (list_nav.rs:16-18) plus its `m.cmd` pass-through (list_nav.rs:130): Alt,
/// a non-primary Ctrl/Logo and Cmd/Ctrl chords leave the list alone.
pub fn list_key(key: &Key, mods: &Mods) -> Option<NavStep> {
    if mods.alt || (mods.ctrl && !mods.cmd) || (mods.logo && !mods.cmd) || mods.cmd {
        return None;
    }
    Some(match key {
        Key::Up => NavStep::Up,
        Key::Down => NavStep::Down,
        Key::PageUp => NavStep::PageUp,
        Key::PageDown => NavStep::PageDown,
        Key::Home => NavStep::Home,
        Key::End => NavStep::End,
        _ => return None,
    })
}

/// Rows a Page Up / Page Down jumps across in a viewport of `viewport` points
/// with `row_height` rows: one less than a full screen so context stays
/// visible, and at least one (rune-kit list_nav.rs:11-13).
pub fn page_size(viewport: f32, row_height: f32) -> usize {
    ((viewport / row_height.max(1.0)).floor() as usize).saturating_sub(1).max(1)
}

/// The roving target row in a list of `len` rows: `None` when the list is
/// empty. Steps stop at the ends — a `list` group never wraps, as NSTableView
/// and rune-kit's `NavPolicy::list` do (list_nav.rs:77-79) — and `at` is the
/// focused row, `None` when the list has none yet (then Down lands on the
/// first row and Up on the last, as rune-kit does).
///
/// LAW: focus_order_roving_stop
/// LAW: focus_order_roving_step
/// LAW: focus_order_roving_home
/// LAW: focus_order_roving_end
pub fn nav_target(step: NavStep, at: Option<usize>, len: usize, page: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match step {
        NavStep::Home => 0,
        NavStep::End => len - 1,
        NavStep::PageDown => at.map_or(0, |r| (r + page).min(len - 1)),
        NavStep::PageUp => at.map_or(0, |r| r.saturating_sub(page)),
        NavStep::Down => at.map_or(0, |r| (r + 1).min(len - 1)),
        NavStep::Up => at.map_or(len - 1, |r| r.saturating_sub(1)),
    })
}

/// The next roving row for a key event: decodes the key, sizes the page jump
/// from the viewport, and resolves the target. A room list or message list
/// calls this from its `on_key`; the gallery exercises it.
pub fn roving_target(
    at: Option<usize>,
    ev: &KeyEvent,
    len: usize,
    viewport_h: f32,
    row_h: f32,
) -> Option<usize> {
    let step = list_key(&ev.key, &ev.mods)?;
    let page = page_size(viewport_h, row_h);
    nav_target(step, at, len, page)
}

/// A roving-focus list container: one Tab stop whose arrow keys rove among
/// the rows (the rune-kit sidebar idiom, shell/sidebar.rs:133:
/// `role("list") + focus_group + focus_follows`).
pub fn roving_list(el: El) -> El {
    el.role("list").focus_group().focus_follows()
}

/// A list row with its accessible name and place in the set (ARIA
/// `listitem` + `posinset`/`setsize`), focusable and roving-selected. The row
/// shows focus by its fill, not a ring (rune/src/el/focus.rs:282-284), so it
/// opts out of the default ring; the gallery paints the fill.
pub fn list_row(el: El, label: String, position: usize, size: usize, selected: bool) -> El {
    el.role("listitem")
        .label(label)
        .position_in_set(position, size)
        .focusable(true)
        .focus_selected(selected)
        .no_focus_ring()
}

/// The accessible name of a room row, as the ticket asks: name, platform,
/// unread count and the last message's preview — "Family, WhatsApp, 2
/// unread, last message …". The count uses chat_core's compact badge label
/// (state.rs:972: 1.2K, 99K+), so a huge unread never blows the row up.
pub fn row_label(name: &str, platform: &str, unread: u32, preview: Option<&str>) -> String {
    let mut label = format!("{name}, {platform}");
    if unread > 0 {
        label.push_str(", ");
        label.push_str(&compact_badge_label(unread));
        label.push_str(" unread");
    }
    if let Some(preview) = preview.filter(|p| !p.trim().is_empty()) {
        label.push_str(", last message ");
        label.push_str(preview);
    }
    label
}

// ---------------------------------------------------------------------------
// Focus trap for overlays (modal)
// ---------------------------------------------------------------------------

/// Where keyboard focus belongs while an overlay's open state flips: inside
/// the overlay while it is open, back on the trigger the moment it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayFocus<'a> {
    /// The overlay is open: focus stays trapped inside it.
    Inside,
    /// The overlay closed: focus returns to the keyed control that opened it.
    Trigger(&'a str),
}

///
/// LAW: focus_order_trap_while_open
/// LAW: focus_order_return_on_close
pub fn overlay_focus(open: bool, trigger: &str) -> OverlayFocus<'_> {
    if open {
        OverlayFocus::Inside
    } else {
        OverlayFocus::Trigger(trigger)
    }
}

/// Moves focus when an overlay opens or closes: while it is open focus stays
/// trapped inside (Rune's `El::modal` traps it, el/focus.rs:291-296), and
/// once it closes the trigger's key gets focus back with a ring
/// (`Tx::focus`, el/tx.rs:507). The gallery and, later, the real overlays
/// call this from their dismiss handlers.
pub fn focus_overlay(open: bool, trigger: &str, tx: &mut Tx) {
    match overlay_focus(open, trigger) {
        OverlayFocus::Inside => {}
        OverlayFocus::Trigger(key) => tx.focus(key, true),
    }
}

// ---------------------------------------------------------------------------
// Focus ring, high contrast, text scaling
// ---------------------------------------------------------------------------

/// The keyboard focus ring's colour: the system contrast theme's highlight
/// when the OS asks for more contrast (`cx.system_contrast()`,
/// platform/preferences.rs:110-126), else the theme's focus ring
/// (`Roles::focus_ring`, T-37's accent-seeded kit ring).
pub fn ring_color<S>(cx: &Cx<S>, roles: &super::theme::Roles) -> Color {
    cx.system_contrast()
        .map_or(roles.focus_ring, |contrast| contrast.highlight)
}

/// Whether the OS asks for more contrast: a Windows contrast theme or macOS
/// Increase Contrast (rune cx.rs:309-317).
pub fn high_contrast<S>(cx: &Cx<S>) -> bool {
    cx.system_contrast().is_some() || cx.system_increased_contrast()
}

/// Puts the focus-visible ring on a focusable control: 2 pt at +2 pt in
/// `ring_color` (el/focus.rs:227-234).
pub fn focus_ring(el: El, color: Color) -> El {
    el.focus_ring(RING_WIDTH, RING_OFFSET, color)
}

/// The user's text zoom, clamped to the 90..=150 band: a stored or typed
/// value outside the band can never take effect.
///
/// LAW: text_zoom_floor
/// LAW: text_zoom_band
/// LAW: text_zoom_cap
pub fn clamp_zoom(pct: u16) -> u16 {
    pct.clamp(ZOOM_MIN, ZOOM_MAX)
}

/// A token size at the user's zoom: `base * zoom / 100`, the zoom clamped to
/// the band first. The OS text size rides the same band — Rune reports the
/// display scale factor, and the app multiplies it in before storing (see
/// docs/design/a11y.md).
pub fn scaled_size(base: f32, zoom_pct: u16) -> f32 {
    base * f32::from(clamp_zoom(zoom_pct)) / 100.0
}

/// A text style at the user's zoom.
pub fn scaled_font(base: TextStyle, zoom_pct: u16) -> TextStyle {
    TextStyle {
        size: scaled_size(base.size, zoom_pct),
        ..base
    }
}

/// The skip-to-composer key: Ctrl+Enter (Cmd+Enter on macOS) from anywhere
/// moves focus to the composer. Pure binding, no state rule.
pub fn is_skip_composer(key: &Key, mods: &Mods) -> bool {
    matches!(key, Key::Enter) && (mods.ctrl || mods.cmd)
}