# T-37 — Design tokens + light/dark/system themes

One source of truth for the app's look: `crates/app-ui/src/design/theme.rs`
(tokens, roles, the preference law) and `crates/app-ui/src/design/gallery.rs`
(the gallery that renders them). Screenshots: `target/ux/t37-{dark,light}-{1440x900,1024x640}.png`,
regenerate with `cargo run -p app-ui --example proto_theme -- --check`.

## Design reference followed

Rune's demo is the visual starting point (pinned checkout
`C:\Users\KOMPUTER\.cargo\git\checkouts\rune-c9b805e9ed8a3730\8b877aa\demo`):

- `demo/kit/shell-dark.png`, `demo/kit/shell-light.png` — the gallery's shell:
  rune-kit `SplitView` + `Sidebar`/`SidebarRow` (lettermark chip, name, status
  dot), framed main pane, inset toolbar. Source: `crates/rune-kit/examples/shell.rs`,
  `crates/rune-kit/src/shell/{sidebar,split,toolbar}.rs`. Used instead of a
  hand-rolled layout.
- `demo/settings-dark.png`, `demo/settings-light.png` — the Appearance card:
  `SegmentedControl` System/Light/Dark (rune-kit `controls/segmented.rs:30`) and
  grouped rounded cards with soft borders, as in the demo's settings page.
- `demo/opencode/*.png` — sidebar lettermark chips in brand colours and status
  dots; the platform sidebar rows copy that pattern.
- `demo/light/chat.png` — chat bubbles: rounded corners and in/out tinting drove
  `BUBBLE_RADIUS` (one step past the kit's `radius.xl`).
- `demo/sticky-headers.png` — noted for the later integration ticket (sticky date
  headers); not part of this gallery.
- `demo/motion/*` + `crates/rune-motion` — motion tokens stay the kit's
  (`kit.motion`); the gallery hands `cx.is_reduced_motion()` to `SplitView` so the
  shell honours OS reduce-motion.
- `demo/text/inter-*.png` — the type scale in the gallery is the kit's `Type`
  (Rune's own text setup), rendered verbatim.
- `crates/rune/examples/custom_titlebar.rs` — the shell's titlebar handling
  (`SplitView::titlebar_inset(cx.titlebar_inset())`).
- `crates/rune-kit/src/tokens/{kit,neutral,palette}.rs` — the token set the theme
  builds on; `crates/rune/src/platform/accent.rs` — the OS accent.

## What Rune ships (file:line, pinned rev 8b877aa)

- `rune-core/src/tok.rs` — `space` (S1–S6, :11), `radius` (SM/MD/LG, :18),
  `type_` (BODY/LABEL/SECTION/TITLE/MONO_CAPTION, :136), `Theme` dark+light
  (:148, `theme()` :168), `accent(i, dark)` + `ACCENT_NAMES` (:210).
- `rune-kit/src/tokens/neutral.rs:17` — `Kit::neutral(dark)`: a full `Palette`,
  `Elevation`, `Type`, `Radius`, `Motion` derived from `rune::tok`.
- `rune-kit/src/tokens/palette.rs:110,123` — `Kit::from_palette(_focus)`: derives
  surfaces, text tiers (4.5:1 muted / 3:1 faint floors, :138), borders, states and
  elevation from a three-colour seed; focus ring selectable (:144).
- `rune-kit/src/tokens/palette.rs:16` — the WCAG contrast formula (private; ours
  mirrors it in `theme::contrast`).
- `rune/src/runtime/cx.rs:204` — `Cx::system_dark()`; live OS theme changes arrive
  via winit `ThemeChanged` → `Runtime::set_system_dark`
  (`rune/src/window/host/events.rs:381`), so System follows the OS without polling.
- `rune/src/platform/accent.rs:57` — `system_accent()`: the OS accent + focus ring,
  live on macOS, default blue elsewhere; `Cx::accent()` / `Cx::focus_color()`
  (`runtime/cx.rs:286,291`) re-run the view when it changes.
- `rune-kit/src/tokens/neutral.rs:98-110` — named elevation levels (raised,
  floating, overlay, …) as `Vec<Shadow>`; `El::shadows` paints them.
- Headless: `rune::tooling` (`--snap`, `--size`, `--theme`) — the same child-process
  screenshot trick as `examples/ui_smoke.rs`.

## What we use, and the decisions

- **Base:** `theme::kit(dark, accent)` = `Kit::from_palette_focus(PaletteSeed {
  bg, fg, accent }, PaletteFocus::Custom(accent))` seeded with `rune::tok::theme(dark)`,
  accent = `cx.accent()`. Nothing is re-declared: radius, type, elevation and motion
  are the kit's (`kit.radius`, `kit.ty`, `kit.elevation`, `kit.motion`).
- **Focus ring = the accent at full strength**, the kit's own neutral choice
  (`tokens/neutral.rs:60`). The OS focus ring arrives at 50% alpha
  (`platform/accent.rs:46`), which composites to 1.33:1 on light bg — under the 3:1
  floor — so the ring uses the opaque accent. `Cx::focus_color()` stays available
  when a later ticket wants AppKit's exact ring.
- **Additions the kit lacks** (the only values in `Roles`): `bubble_in` (= `layer_02`),
  `bubble_out` (= the accent fill), `badge` (= the accent fill), the callout washes
  `warn_bg`/`danger_bg` — dark: the status ink at 8% over surface 1; light: white
  tinted 35% toward a vivid hue, because mixing toward the dark ink desaturates
  to grey — so a warning card reads as amber and an error as red), and the status inks — the kit's status
  fg misses 4.5:1 on light, so `Roles::of` re-picks its lightness (0.75 dark /
  0.42 light at the kit's hues 150/80/25).
- **Accent fill vs accent:** the bright OS accent carries white at only ~3.6:1, so
  the chat-app fills (send, badge, own bubbles) use `accent_fill`: the smallest
  linear mix of the accent toward black whose luminance gives white >= 4.6:1, a
  margin over the floor so rounding and other OS accents keep it
  (`theme::accent_fill`, one division — luminance scales linearly in `t`). The
  bright accent stays for links, the focus ring and rings on surfaces, all audited
  at 3:1. `accent_text` is white by construction. Verified for a second accent
  (`tok::accent(1)`, purple) in the audit: still 4.60:1 on the quantized colour,
  as are the bright OS accents — yellow `#8e7100` 4.65, green `#20863a` 4.63,
  orange `#ad6300` 4.60. A bright accent that fails 3:1 on bg (yellow on light)
  hands link and ring duty to the fill (`accent_link`), audited at 3:1.
- **Accent source:** `Theme = System` follows the OS accent (`cx.accent()`,
  `platform/accent.rs:57`, live on macOS); an explicit Light/Dark pins
  `SystemAccent::DEFAULT` for that appearance.
- **Text tiers:** primary = `text_base`; secondary = kit muted mixed 45% toward
  base; muted = kit muted mixed 30% toward base — the kit's muted clears 4.5:1 over
  the seed bg but not over the derived surfaces (4.24:1), the mix closes it.
- **Brand colours** (`theme::brand`): Telegram `#2AABEE`, WhatsApp `#25D366`,
  Slack `#4A154B`, Instagram `#E4405F`, Messenger `#1877F2`. Logos: exempt from the
  contrast floor like a photograph; their lettermark inks use `on_accent`
  (black/white, whichever wins), all ≥ 4.96:1.
- **Spacing:** `theme::spacing` is a 4-pt scale; S1/S2/S3/S6 equal
  `rune::tok::space`'s values, S4/S5/S8 extend it. Radius/type/elevation are not
  duplicated.
- **Theme preference:** `ThemePreference { System, Light, Dark }` lives in
  chat-core `Settings` (persisted, atomic save + quarantine like the rest) and the
  gallery's segmented control writes it. Law below.
- **Isolation:** new files only (`src/design/{mod,theme,gallery}.rs` + one
  `pub mod design;` line in `lib.rs`); the real screens adopt the tokens later.

## Law → Rust map

| Law (`spec/LAWS.bend`) | Proof (`spec/PROOF.bend`) | Rust mirror |
| :-- | :-- | :-- |
| `theme_preference_precedence` | `Laws.theme_preference_precedence` | `design::theme::theme_dark` (Light branch), called from `design::gallery::view` |
| `theme_preference_dark_precedence` | `Laws.theme_preference_dark_precedence` | same fn, Dark branch |
| `theme_preference_system_follows_os` | `Laws.theme_preference_system_follows_os` | same fn, System branch |
| `settings_theme_known_light` / `settings_theme_known_dark` / `settings_unknown_theme_defaults` | same names in `spec/PROOF.bend` | `chat_core::settings::theme_from_preference`, called from `Settings`'s `stored_theme` deserialiser |

An explicit choice ignores the OS; `System` equals `cx.system_dark()`, which Rune
updates live (`window/host/events.rs:381`).

## Token values (hex, from the audit run)

| Role | Dark | Light |
| :-- | :-- | :-- |
| bg | `#121314` | `#f0f1f4` |
| surface 1 | `#1b1c1e` | `#e8eaef` |
| surface 2 | `#222325` | `#e0e2e6` |
| surface 3 | `#292a2c` | `#dadce0` |
| border | `#eff0f2` @α | `#1a1c1f` @α |
| text primary | `#eff0f2` | `#1a1c1f` |
| text secondary | `#cdced0` | `#545558` |
| text muted | `#c2c3c5` | `#5d5f62` |
| accent / badge | `#0a84ff` / `#0773e1` | `#007aff` / `#0070ec` |
| accent link | `#0a84ff` | `#007aff` |
| accent text | `#ffffff` | `#ffffff` |
| success | `#65c67d` | `#00601c` |
| warn | `#dca331` | `#733f00` |
| warn bg (callout) | `#493820` | `#fff6de` |
| danger | `#fa8880` | `#892122` |
| danger bg (callout) | `#533130` | `#ffefec` |
| bubble in | `#222325` | `#e0e2e6` |
| bubble out | `#0773e1` | `#0070ec` |
| focus ring | `#0a84ff` | `#007aff` |

## Contrast ratios (audit, `--check`)

Every text/background pair ≥ 4.5:1; ring and chip inks ≥ 3:1.

| Pair | Dark | Light |
| :-- | :-- | :-- |
| primary/bg | 16.35 | 15.14 |
| primary/surface1 | 15.00 | 14.26 |
| primary/surface2 | 13.83 | 13.21 |
| primary/surface3 | 12.59 | 12.41 |
| secondary/bg | 11.79 | 6.58 |
| secondary/surface1 | 10.82 | 6.20 |
| muted/bg | 10.55 | 5.70 |
| muted/surface1 | 9.68 | 5.37 |
| muted/surface3 | 8.12 | 4.68 |
| badge ink/accent fill | 4.62 | 4.64 |
| bubble-in ink | 13.83 | 13.21 |
| bubble-out ink (white on fill) | 4.62 | 4.64 |
| success/bg | 8.85 | 6.87 |
| warn/bg | 8.25 | 7.57 |
| danger/bg | 7.90 | 8.05 |
| warn/callout wash | 4.96 | 7.95 |
| danger/callout wash | 4.83 | 8.13 |
| focus ring/bg (3:1) | 5.11 | 3.55 |
| accent link/bg (3:1) | 5.11 | 3.55 |
| accent link/surface2 (3:1) | 4.32 | 3.10 |
| brand inks/chips (3:1) | 4.96–14.00 | 4.96–14.00 |

The audit repeats every pair with a second accent (`tok::accent(1)`, purple):
the accent fill stays at exactly 4.50:1 and the callouts unchanged, so the fill
maths hold for any OS accent.

## Screenshots

`target/ux/t37-dark-1440x900.png`, `t37-light-1440x900.png`,
`t37-dark-1024x640.png`, `t37-light-1024x640.png`. Below 640 pt the main column
scrolls (the chat card sits below the fold); that is the scroll view working,
not a clipped layout.

## Not done here

- Integration into the real screens (later ticket); `lib.rs` keeps its own
  `tok::theme` usage until then.
- rune-kit components beyond the shell/segmented control (switches, cards) come
  with that integration.