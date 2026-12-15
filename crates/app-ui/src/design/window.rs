//! T-38 window chrome: ChatMux's titlebar band, the window backdrop and the
//! persisted-window-geometry law. Design-track code; the real screens adopt it
//! in a later ticket. `docs/design/window-chrome.md` maps every choice to its
//! Rune source.
//!
//! Rune ships the window controls: `App::titlebar(Titlebar::new(h))` draws
//! min/max/close over the view's trailing edge with the caption palette
//! (`window/titlebar/caption.rs`), Win11 snap layouts over maximize, and
//! double-click / drag / right-click window menu on any `.window_drag()`
//! region. This module adds only what ChatMux needs on top: the band's own
//! content (app name + search slot), the backdrop material and geometry
//! restore.

use std::path::Path;

use rune::{Color, Cx, El, SystemMaterial, TextEdit, el, row, text, text_input};
use rune_kit::{Kit, shell::WindowTitlebar};
use serde::{Deserialize, Serialize};

use super::icons;

/// The titlebar band height: rune-kit's shell band (shell/titlebar.rs:8).
pub const TITLEBAR_HEIGHT: f32 = 44.0;

/// The smallest window the user can resize to, in points.
pub const MIN_SIZE: (f32, f32) = (900.0, 600.0);

/// The Fold single-column cap, in points. The window minimum leaves a
/// 20 pt margin at 900 wide, so the centred column never touches the edges.
pub const FOLD_COLUMN_MAX: f32 = 880.0;

/// Item 19 Fold budgets (spec geometry): identity bar, composer, Next row.
/// Caption bottom sits above the Preview zoom bar (PAD 12 + bar 36 + gap 4).
pub const FOLD_IDENTITY_H: f32 = 72.0;
pub const FOLD_COMPOSER_H: f32 = 74.0;
pub const FOLD_NEXT_H: f32 = 68.0;
pub const FOLD_CAPTION_BOTTOM: f32 = 52.0;

/// LAW: fold_window_min_900x600
/// LAW: fold_column_capped_880
pub fn fold_geometry_ok() -> bool {
    let (identity, composer, next, caption) = chat_core::fold_geometry_heights();
    MIN_SIZE.0 == 900.0
        && MIN_SIZE.1 == 600.0
        && FOLD_COLUMN_MAX == 880.0
        && FOLD_IDENTITY_H == identity
        && FOLD_COMPOSER_H == composer
        && FOLD_NEXT_H == next
        && FOLD_CAPTION_BOTTOM == caption
}

/// The window size on a first run and after a failed restore.
pub const DEFAULT_SIZE: (f32, f32) = (1280.0, 800.0);

/// ChatMux's titlebar band: the app name at the leading edge and an optional
/// search slot centred between the two; the runtime draws min/max/close at the
/// trailing edge. The band drags the window and double-clicks to maximise;
/// the search field keeps its presses (`no_window_drag`).
pub fn titlebar<S>(cx: &mut Cx<S>, kit: &Kit, app_name: &str, search: Option<El>) -> El {
    cx.caption_color(if kit.dark { Color::WHITE } else { Color::BLACK });
    let mut band = WindowTitlebar::from_insets(cx.chrome_insets())
        .height(TITLEBAR_HEIGHT)
        .key("design-titlebar")
        .leading(text(app_name).font(kit.ty.ui_medium).color(kit.c.text_base));
    if let Some(search) = search {
        band = band.tabs(
            row()
                .w_full()
                .center_y()
                .child(el().grow(1.0))
                .child(search.no_window_drag())
                .child(el().grow(1.0)),
        );
    }
    band.build(kit)
}

/// The compact search field for the titlebar: T-43's search icon, a rounded
/// kit surface and the placeholder. It keeps its presses and never the window
/// drag, so the bare spacers the band leaves around it still move the window.
pub fn search_field<S: 'static>(
    edit: &TextEdit,
    kit: &Kit,
    on_edit: impl for<'a> Fn(&'a mut S) -> &'a mut TextEdit + 'static,
) -> El {
    row()
        .key("titlebar-search")
        .center_y()
        .w(320.0)
        .h(30.0)
        .px(10.0)
        .gap(6.0)
        .radius(kit.radius.md)
        .fill(kit.c.bg_base)
        .border(1.0, kit.c.border_weak)
        .child(icons::Icon::Search.element(14.0, kit.c.text_muted))
        .child(
            text_input(edit, kit.ty.ui_compact)
                .key("titlebar-search-input")
                .single_line()
                .grow(1.0)
                .shrink()
                .color(kit.c.text_base)
                .placeholder("Search chats", kit.c.text_faint)
                .label("Search chats")
                .on_edit(on_edit),
        )
        .no_window_drag()
}

/// The window backdrop: Rune's system material where the OS paints one, the
/// theme tint elsewhere. rev 8b877aa ships `SystemMaterial::{Glass, Popover}`
/// and no Mica/Acrylic variant (`el/backdrop.rs:14`,
/// `system_material/mod.rs:126`), so Windows keeps the solid fill.
pub fn backdrop(root: El, tint: Color) -> El {
    root.system_material(SystemMaterial::Glass).fill(tint)
}

/// A persisted window rectangle. Zero fields mean "never written";
/// `restored_geometry` reads them through the restore laws. Widths and
/// heights are capped on load (`cap`) so hand-edited files stay sane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowGeometry {
    pub x: i64,
    pub y: i64,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

/// The monitor work area a restored rectangle is clamped onto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub x: i64,
    pub y: i64,
    pub width: u32,
    pub height: u32,
}

/// Widths and heights from a file are capped so the rectangle fields and the
/// edge math stay sane no matter what a hand-edited file holds.
fn cap(v: u32) -> u32 {
    v.min(i32::MAX as u32)
}

impl WindowGeometry {
    /// The saved rectangle, or None when the file is missing or unreadable.
    /// A corrupt file logs a redacted warning (the path only, never the
    /// contents) and falls back to the defaults; the next `save` rewrites a
    /// valid file.
    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        match serde_json::from_str::<Self>(&raw) {
            Ok(mut saved) => {
                saved.width = cap(saved.width);
                saved.height = cap(saved.height);
                Some(saved)
            }
            Err(_) => {
                eprintln!("chatmux: window geometry {} unreadable; using defaults", path.display());
                None
            }
        }
    }

    /// Writes through a temp file and rename, so a crash never leaves a
    /// half-written rectangle (same shape as `chat_core::Settings::save`).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let Some(parent) = path.parent() else {
            return Err(String::from("window geometry path has no parent"));
        };
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        let body =
            serde_json::to_vec_pretty(self).map_err(|error| format!("geometry encode: {error}"))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, body)
            .map_err(|error| format!("cannot write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, path)
            .map_err(|error| format!("cannot replace {}: {error}", path.display()))
    }
}

/// A restored dimension: kept when it fits `[min, work]`, the default when it
/// is too small or never written, clamped to the work area when too large.
/// Mirrors `restore_dim` in `spec/LAWS.bend`.
///
/// LAW: window_geometry_restore_dim_clamped
/// LAW: window_geometry_restore_too_small_defaults
/// LAW: window_geometry_restore_fitting_kept
pub fn restore_dim(saved: u32, min: u32, work: u32, default: u32) -> u32 {
    if window_dim_fits(saved, min, work) {
        saved
    } else if saved < min {
        default
    } else {
        work
    }
}

fn window_dim_fits(saved: u32, min: u32, work: u32) -> bool {
    saved >= min && saved <= work
}

/// A restored origin: the saved one when inside `[lo, hi]`, else the nearer
/// bound. `hi` is the work area's far end minus the (already clamped) size, so
/// the moved rectangle's far edges land inside the work area. Mirrors
/// `restore_origin` in `spec/LAWS.bend`; `i64` keeps a monitor left of the
/// primary (negative origin) and huge saved values in range.
///
/// LAW: window_geometry_restore_origin_clamped
pub fn restore_origin(saved: i64, lo: i64, hi: i64) -> i64 {
    if saved < lo {
        lo
    } else if saved > hi {
        hi
    } else {
        saved
    }
}

/// The restored rectangle's far edges land inside the work area. Mirrors
/// `rect_inside` in `spec/LAWS.bend` (the bend model has no negative
/// coordinates, so only the far-edge half is proved there).
///
/// LAW: window_geometry_restore_clamped
pub fn rect_inside(rect: &WindowGeometry, area: &WorkArea) -> bool {
    let right = rect.x + rect.width as i64;
    let bottom = rect.y + rect.height as i64;
    let area_right = area.x + area.width as i64;
    let area_bottom = area.y + area.height as i64;
    rect.x >= area.x && rect.y >= area.y && right <= area_right && bottom <= area_bottom
}

/// The saved rectangle and a work area share some space. Mirrors
/// `spans_overlap` in `spec/LAWS.bend`.
///
/// LAW: window_geometry_restore_monitor_overlap
/// LAW: window_geometry_restore_monitor_disjoint_primary
fn spans_overlap(saved: &WindowGeometry, area: &WorkArea) -> bool {
    saved.x < area.x + area.width as i64
        && area.x < saved.x + saved.width as i64
        && saved.y < area.y + area.height as i64
        && area.y < saved.y + saved.height as i64
}

/// The overlapping area of `saved` and `area`, 0 when disjoint.
fn overlap_area(saved: &WindowGeometry, area: &WorkArea) -> i64 {
    let left = saved.x.max(area.x);
    let right = (saved.x + saved.width as i64).min(area.x + area.width as i64);
    let top = saved.y.max(area.y);
    let bottom = (saved.y + saved.height as i64).min(area.y + area.height as i64);
    let width = (right - left).max(0);
    let height = (bottom - top).max(0);
    width * height
}

/// The work area a restored rectangle lands on: the overlapping one, the
/// first (primary) on a tie or when the saved rectangle touches none. The
/// overlap magnitude is placement, not a state rule; the keep/drop decision
/// is `spans_overlap` above.
pub fn pick_work_area<'a>(saved: &WindowGeometry, areas: &'a [WorkArea]) -> Option<&'a WorkArea> {
    let mut best: Option<(&WorkArea, i64)> = None;
    for area in areas {
        if !spans_overlap(saved, area) {
            continue;
        }
        let overlap = overlap_area(saved, area);
        if best.is_none_or(|(_, current)| overlap > current) {
            best = Some((area, overlap));
        }
    }
    best.map(|(area, _)| area).or_else(|| areas.first())
}

/// The rectangle to open with: the saved one — or the default when nothing
/// sane was saved — shrunk to fit, then moved so the whole rectangle sits
/// inside `area`; `maximized` comes from the saved rectangle (the default's
/// when nothing was saved). A work area smaller than `min` can still overflow
/// the rectangle; then the default wins unclamped.
pub fn restored_geometry(
    saved: Option<&WindowGeometry>,
    area: &WorkArea,
    min: (u32, u32),
    default: &WindowGeometry,
) -> WindowGeometry {
    let source = saved.unwrap_or(default);
    let width = restore_dim(source.width, min.0, area.width, default.width);
    let height = restore_dim(source.height, min.1, area.height, default.height);
    let rect = WindowGeometry {
        x: restore_origin(
            source.x,
            area.x,
            area.x + area.width as i64 - width as i64,
        ),
        y: restore_origin(
            source.y,
            area.y,
            area.y + area.height as i64 - height as i64,
        ),
        width,
        height,
        maximized: source.maximized,
    };
    if rect_inside(&rect, area) {
        rect
    } else {
        *default
    }
}