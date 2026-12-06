# T-38 — Window chrome: custom titlebar, backdrop, geometry restore

Design track (isolation rule: new files under `crates/app-ui/src/design/` only;
the real screens adopt this in a later ticket). Code: `crates/app-ui/src/design/
window.rs`; gallery: `crates/app-ui/examples/proto_window.rs`.

## What Rune offers (pinned rev `8b877aa`)

| Feature | Source | Note |
| :-- | :-- | :-- |
| Custom titlebar | `crates/rune/src/app.rs:183` (`App::titlebar`), `window/titlebar.rs:32-53` (`Titlebar::new(h)`, `CAPTION_BUTTON_WIDTH = 46.0`) | The app draws the band; controls draw over it. |
| Caption buttons | `window/titlebar/caption.rs:13-21` | min/max/close, runtime-drawn at the trailing edge (Windows). Palette: close red `{0.8075, 0.0058, 0.0169}`; hover = symbol × `0x1A/255`; press `0x33/255`; close press `0x98/255`; disabled `0x5C/255`. Symbol colour via `Cx::caption_color` (`runtime/cx.rs:225`). |
| Drag / double-click / menu | `el/layout.rs:596` (`El::window_drag`), `runtime/input/titlebar.rs:133`, `window/chrome.rs:106-138` | Press moves the window, second press maximises, right-click opens the window menu. |
| Snap layouts | `platform/win32/frame.rs:1-25` | Win11 snap-layouts flyout over HTMAXBUTTON; resize edges and animations kept. |
| Insets | `window/titlebar.rs:94-107` (`ChromeInsets`), `runtime/cx.rs:219` (`Cx::chrome_insets`) | What the traffic lights / caption buttons take. |
| Backdrop | `el/backdrop.rs:14` (`El::system_material`), `system_material/mod.rs:18,126` | Only `SystemMaterial::{Glass, Popover}`; macOS-native, elsewhere an element fill fallback (`fallback_fill`). `Glass` sets continuous corners. `El::backdrop_blur` (`el/backdrop.rs:34`) is the portable blur. |
| Geometry | `window/spec.rs:72-119` (`WindowOptions::position/physical_size/min_size`), `window/handle.rs:89` (`WindowHandle::placement`), `window/spec.rs:44-60` (`Display`) | Persist = save a placement; restore = feed it back. |
| Headless | `tooling/headless.rs:103`, `tooling/args.rs:138-150` | `--snap/--size/--scale/--theme`; `App::headless_runtime` for layout checks. |
| Canonical app example | `crates/rune/examples/custom_titlebar.rs` | Insets + `caption_color` + drag band pattern. |

## What we use

- `design::window::titlebar(cx, kit, app_name, search)` — rune-kit
  `shell::WindowTitlebar` (`crates/rune-kit/src/shell/titlebar.rs:18-134`:
  an insets-aware `.window_drag()` band, `role("toolbar")`) carrying the app
  name at the leading edge and an optional centred search slot. Caption
  buttons, snap layouts, double-click-maximise and the window menu come from
  the runtime — nothing hand-rolled.
- `design::window::search_field(edit, kit, on_edit)` — the titlebar search
  slot: T-43's Lucide search icon (`design/icons.rs`), a rounded kit surface
  (`radius.md`, `bg_base` fill, `border_weak` edge) and the placeholder. The
  field keeps its presses (`no_window_drag`); the bare spacers the band leaves
  around it still move the window.
- `design::window::backdrop(root, tint)` — `system_material(Glass)` + the
  theme fill; the solid fill is the Windows fallback (no Mica in this rev).
- `design::window::WindowGeometry` + `restore_dim` / `restore_origin` /
  `rect_inside` / `restored_geometry` / `pick_work_area` — persisted
  size/position/maximized, shrunk and moved onto a visible monitor (laws
  below); the monitor with the largest overlap wins, the primary on a tie or
  when disjoint. Save is atomic (temp + rename), same shape as
  `chat_core::Settings::save`; a corrupt file logs a redacted warning (path
  only) and the next save rewrites a valid file.
- Constants: `TITLEBAR_HEIGHT = 44.0` (rune-kit's shell band height,
  `shell/titlebar.rs:8`), `MIN_SIZE = (900, 600)`, `DEFAULT_SIZE = (1280, 800)`.

## Laws (`spec/LAWS.bend`, proofs in `spec/PROOF.bend`)

- `window_geometry_restore_clamped` — the restored rectangle's far edges land
  inside the work area (`rect_inside`).
- `window_geometry_restore_dim_clamped` — an oversized dimension clamps to the
  work area.
- `window_geometry_restore_too_small_defaults` — a too-small (or never
  written) dimension falls back to the default.
- `window_geometry_restore_fitting_kept` — a fitting dimension is kept.
- `window_geometry_restore_origin_clamped` — the origin moves inside
  `[lo, hi]`, `hi` = work area far end minus the clamped size, so right and
  bottom edges end up inside.
- `window_geometry_restore_monitor_overlap` /
  `window_geometry_restore_monitor_disjoint_primary` — the saved rectangle
  picks the overlapping work area; disjoint falls back to the first (primary).

Mirror: `restore_dim`, `restore_origin`, `rect_inside`, `spans_overlap` in
`design/window.rs`, called from `restored_geometry` / `pick_work_area`
(production src). Runnable cases: `proto_window.rs` `checks()` (containment,
too-small default, fitting kept, missing file, monitor pick, primary
fallback).

## Decisions and ceilings

- **No Mica/Acrylic at this rev.** `SystemMaterial` ships only `Glass` and
  `Popover` (`system_material/mod.rs:18`); elsewhere the element fill paints
  (`mod.rs:126`). Windows therefore keeps the solid fill — the "Mica/backdrop"
  slot is reserved for a Rune rev that adds a Mica variant. (`ponytail` in
  `window.rs`.)
- **Whole-rect containment.** Sizes shrink to the work area first, then the
  origin moves so the right and bottom edges land inside — the default path
  runs through the same clamps, so a 1366x728 work area gets 1280x728, not
  1280x800. A rectangle that still does not fit (a work area smaller than
  `min`) falls back to the default unclamped. `rect_inside` re-checks it in
  `restored_geometry`; widths and heights are capped on load and the edge
  math is `i64`, so hand-edited or huge values cannot overflow.
- **Corrupt `window.json` → defaults** with a redacted warning (path only,
  never the contents); the next `save` rewrites a valid file. No quarantine
  yet (`Settings` quarantines; add it if users report losing the rectangle).
- **Caption palette constants are `pub(crate)`**, so the proto legend repeats
  the values (`proto_window.rs`); the live buttons are the runtime's.
- **macOS/Linux**: the same `.titlebar()` band applies; macOS traffic lights
  lead (`Titlebar::traffic_lights`), other platforms keep their native frame.
  No platform fork needed at this rev.
- **No new motion** in this ticket, so nothing to gate on reduced-motion;
  caption press/hover are the runtime's.

## Tokens

- Band: 44 pt; leading pad / trailing pad from `ChromeInsets` + 14/12
  (rune-kit defaults).
- Search field: `kit.ty.ui_compact`, fill `c.bg_base` with a 1 pt
  `c.border_weak` edge, radius `radius.md`, T-43 search icon at 14 pt in
  `c.text_muted`, placeholder "Search chats".
- Caption overlays: alpha `0x1A/255` (hover), `0x33/255` (press),
  `0x98/255` (close press), `0x5C/255` (disabled), over the band fill.
- Kit: `Kit::neutral(cx.system_dark())` (`rune-kit/src/tokens/kit.rs`,
  `tokens/neutral.rs:17`) — extend, don't duplicate; theme work is a sibling
  ticket.

## Accessibility

- The search field carries an accessible name (`.label`), silencing Rune's
  "focusable text field has no name" warning; the placeholder mirrors it.
- Caption symbol colour follows the system appearance (`Cx::caption_color`).
- Text contrast uses the kit's neutral tokens (`text_base` on `bg_deep` ≥ 4.5:1
  in both appearances).
- Focus: the field keeps Rune's focus ring; no custom rings added here.

## Demo screens and sources followed

- `demo/kit/shell-dark.png`, `demo/kit/shell-light.png` — band/surface
  contrast quality and the inset-card look the band must sit in.
- `crates/rune/examples/custom_titlebar.rs` — insets, `caption_color`, drag
  band, press-keeping controls.
- `crates/rune-kit/src/shell/titlebar.rs` — `WindowTitlebar` (the band we use).
- `crates/rune-kit/src/tokens/kit.rs` — `Kit` tokens (extend, don't duplicate).
- `crates/rune/src/window/spec.rs` + `window/handle.rs` — geometry persistence
  inputs (`WindowOptions`, `WindowHandle::placement`, `Display`).

## Screenshots

`cargo run -p app-ui --example proto_window -- --snapshots` writes:

- `target/ux/T-38-dark-1440x900.png`
- `target/ux/T-38-light-1440x900.png`
- `target/ux/T-38-dark-1024x640.png`
- `target/ux/T-38-light-1024x640.png`

Windowed: `cargo run -p app-ui --example proto_window` — drag the band,
double-click it to maximise, right-click for the window menu, hover the
caption buttons (close turns red), snap layouts over maximize.