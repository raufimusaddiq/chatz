# T-40: Buttons and controls kit

One consistent set of controls in `crates/app-ui/src/design/controls.rs`, drawn
entirely by rune-kit from semantic tokens. Gallery:
`crates/app-ui/examples/proto_controls.rs` (live window with no arguments;
`-- --shots` writes the screenshots below).

## What Rune offers (pinned rev 8b877aa) and what we use

| Need | Rune source | Use |
| --- | --- | --- |
| Push buttons, variants, sizes, forced states | `rune-kit/src/controls/actions.rs:191` (`Button`, `ButtonVariant` :27, `push_metrics` :153) | `controls::button` maps `Kind` → `ButtonVariant`, `Size` → `ControlSize` |
| Icon-only button + tooltip | `actions.rs:383` (`IconButton`), `.help()` :446 (`El::help`, shown after the hover delay, also the accessible name) | `controls::icon_button`; gallery sets `.help(…)` per button |
| Loading state | `actions.rs:38` (`ButtonVariant::Loading`), `feedback.rs:79` (`Loader`), `feedback.rs:20` (`Spinner`) | `controls::loading_button`: variant colour + `Loader` inside the label; `Loader` for non-button busy work |
| Checkbox / Switch / SegmentedControl | `controls/checkbox.rs:19`, `controls/switch.rs:20`, `controls/segmented.rs:30` | re-exported through `design::controls` (one import path) |
| Labelled text input: label / placeholder / error | `controls/text_input.rs:586` (`TextField`) | used directly in the gallery |
| Password reveal | `rune-edit/src/secure.rs:53,81` (`TextEdit::secure`, `revealed`), `text_input.rs:623` (`TextField::trailing`) | `controls::password_field`: secure edit + eye `IconButton` in the field's trailing slot |
| Badge with compact count | `rune-kit/src/containers/badge.rs:15` (`Badge`), `chat-core/src/state.rs:972` (`compact_badge_label`, T-34's laws) | `controls::badge` = accent `Badge` (the ink-safe accent FILL) with the compact label |
| Shortcut chips | `rune-kit/src/containers/keybind.rs:15` (`Keybind`) | `controls::keycap` |
| Tokens | `rune-kit/src/tokens/kit.rs:230` (`Kit`), `tokens/neutral.rs:17` (`Kit::neutral`) | `controls::kit(dark)` |

Nothing is hand-rolled that Rune ships; `controls.rs` adds only ChatMux's
names (`Kind`, `Size`), the badge's compact label wiring and the password
composition.

## Decisions

- `Kind::Primary` → `ButtonVariant::Submit` re-skinned to the accent in
  `kit()`, which is T-37's `theme::kit(dark, accent)` seeded with the OS
  accent (`rune::system_accent()`), plus this ticket's overrides: every
  accent FILL (badge and switch-on `bg_accent`, submit/contrast) is
  `theme::accent_fill` (the accent darkened until quantized white ink clears
  4.6:1); text, icons and the focus ring keep the raw hue. The 20% white
  sheen (`submit_highlight`) is neutralized to transparent so it cannot wash
  the label. Hover and pressed are black overlays (0.22 / 0.5): measured
  white-on-fill contrast rest/hover/pressed = 4.62/6.80/11.52 dark and
  4.64/6.87/11.49 light. `Secondary` → `Neutral`, `Ghost` → `Ghost`,
  `Danger` → `Danger` as before.
- `Size::Sm` → `ControlSize::Small` (20 pt), `Size::Md` → `ControlSize::Regular`
  (24 pt) — AppKit's control sizes, as rune-kit measures them.
- Loading button (`controls::loading_button`): the kind's own variant colour,
  built disabled (no hover, press or click — `Button::disabled` at build time,
  not `El::disabled` after), with its 12 pt `Loader` visible in the spinner
  slot. Every push button reserves that slot invisibly, front and back, so a
  button swapping to loading never changes width and the rest-state label
  stays centred (measured margins 32/33 px on the Secondary row). Not
  `ButtonVariant::Loading`, which repaints every variant flat grey.
- Busy indicators use `Loader` (ring + turning arc), not `Spinner`: the
  `Spinner` is Soft-Radar's 5×5 dot grid (`feedback/radar.rs:1`), which reads
  as a dot grid in stills; the arc reads as a spinner at any size and pose.
  `Spinner` stays exported for dot-radar uses.
- Forced gallery states come from `rune_kit::State` (`Rest/Hover/Pressed/Focus/
  Disabled`); live hover/press/focus come from the runtime, not this module.
  The submit hover/pressed overlays are a black ramp (0.22 / 0.5): luminance
  steps of 7.3 and 6.3 points, both themes, and white ink only gains contrast.
- The mask lives on the `TextEdit` (`secure`), not in the gallery: the reveal
  toggle only flips `set_revealed`.
- `rune-kit` is a dependency at the same git rev, `default-features = false`
  (the app draws no code, so the syntax lexers stay out).

## Tokens

`controls::kit(dark)` returns `Kit::neutral(dark)`: rune-kit's palette derived
from `rune::tok::theme` — the same tokens the app's screens read today
(`lib.rs` `view`). ponytail: when T-37's theme lands, point `kit` at it (or at
its extension of the kit); no caller changes. Values it fixes today:

- Radii `xs 2 / sm 4 / md 6 / lg 8 / xl 10`; push-button heights 20 (Sm) and
  24 (Md); icon buttons square at the same heights.
- Type: controls `ui` 13/20 (`ui_medium` 500), labels `small` 11/12; the
  gallery's section headings use `ty.ui_medium`.
- Colours: dark and light from `rune::tok::theme`; the accent roles (submit
  and contrast fills, badge fill, switch-on) are the OS accent
  `rune::system_accent().accent(dark)`, the fills stepped to ≥ 4.6:1 against
  white ink; text, icons and the focus ring keep the raw hue.
- Focus ring: `c.border_focus`, 2 pt, on every control (accessibility rule).
- Disabled: 50% layer dim (40% on submit/contrast), handlers dropped.
- Contrast: token pairs (`text_base` on `card`, muted inks) meet 4.5:1 in both
  appearances; icons inherit the same inks (3:1 floor).
- Motion: `tok::motion::SNAPPY` control springs; the runtime's reduced-motion
  gate freezes them (the Loader stops at 12 o'clock, the Spinner holds its
  frozen sweep).

## Screenshots

- `target/ux/` (written by `cargo run -p app-ui --example proto_controls -- --shots`):
  `T-40-controls-{dark,light}-1440x1014.png` and
  `T-40-controls-{dark,light}-1024x1014.png`. The canvas height is measured
  per width (last section's bottom + margin), so every section — buttons and
  states, icon buttons, fields, switches, checkboxes, segmented control,
  badges and keycaps — fits in one frame at both sizes.

## Demo screens followed

- `demo/kit/index-dark.png` / `index-light.png`: the gallery's structure —
  muted section labels, one row per variant with Default / Hover / Pressed /
  Focus / Disabled, sizes and loading beside them.
- `demo/kit/side-ui-button--all-states-dark.png` / `-light.png`: the same
  state rows for buttons specifically.
- `demo/settings-dark.png` / `settings-light.png`: segmented control, switches
  and the grouped-card rhythm the field section follows.
- `demo/kit/shell-*.png` and `crates/rune-kit/src/shell/`: noted for the shell
  ticket, out of T-40's scope.
- `demo/text/inter-*.png`: Rune's built-in Inter is kept (`AppSpec::fonts`
  empty), so the gallery's type matches the demo's text setup.

## State rules

No state rule changed: the kit is pure visuals plus name mappings, and the one
rule-like piece (badge counts: `999`, `1.2K`, `99K+`) is T-34's existing law,
reused through `chat_core::compact_badge_label` rather than restated.