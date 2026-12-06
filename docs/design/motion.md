# T-39 — Motion system: tokens, transitions, reduced motion

Design note for `crates/app-ui/src/design/motion.rs` and its prototype
`crates/app-ui/examples/proto_motion.rs`. Screenshots: `target/ux/T-39-motion-*.png`.

## What Rune offers (pinned rev `8b877aa`)

Rune ships a full animation runtime (`rune-motion`); nothing here hand-rolls it.

| Rune piece | Where | What it gives |
| :--- | :--- | :--- |
| Motion tokens | `rune-motion/src/tokens.rs:12-52` | `INSTANT 0.1/0`, `SNAP 0.25/0`, `SETTLE 0.3/0`, `REFLOW 0.4/0`, `GLIDE 0.32/0`, `MORPH 0.3/0.16`, `POP 0.25/0.15`, `DRIFT 0.85/0` + `_EXIT` partners 10–25 % shorter; `CSS_ENTER/CSS_EXIT` tweens; `REDUCED_FADE`. A spring is duration + bounce. |
| Springs | `rune-motion/src/spring.rs:20-58` | `Spring::new(duration, bounce)`, closed form per damping regime; `Spring::NONE` = instant. |
| Transitions | `rune-motion/src/transition.rs:180-278` | `Transition::opacity/scale/offset/push/blur_replace/asymmetric/combined/springs`; symmetric presets default to `pair::SETTLE` and pop-layout exits; `scale(s)` already carries the fade. |
| El motion builders | `rune/src/el/motion.rs:81-255` | `El::motion/token_motion/transition/offset/matched/animate_layout/press_scale`. |
| Commit motion | `rune/src/el/tx.rs:703-748` | `Tx::instant/animated/motion/motion_curve/settle`; a commit no input caused lands at once unless the handler calls `Tx::animated`. |
| Reduced motion | `rune/src/runtime/cx.rs:315-335` | `Cx::system_reduced_motion` (host), `Cx::is_reduced_motion` (host or view override), `Cx::reduced_motion(on)` (override). |
| OS setting | `rune/src/window/host.rs:338`, `rune/src/platform/preferences.rs:20-26` | Win32 `SPI_GETCLIENTAREAANIMATION` feeds the runtime at window setup; Linux/macOS equivalents in the same file. |
| Kit's reduced rules | `rune-motion/README.md:66` | Travel, scale, shape, blur land instantly; opacity, colour, presence take a 0.18 s fade (`REDUCED_FADE`). Exits run 10–25 % shorter than entrances. |
| Reorder slide | `rune/examples/growth_reorder.rs:75` | Keyed rows in a `GrowthSpec` growth stack slide from where they were drawn into new places; a plain column snaps. |
| Press feel | `rune/examples/expressive_press.rs:17-25` | Press = scale down + slight offset + shadow cut, on the element's motion spring. |

## Demo screens and sources followed

- `demo/motion/press.png` — rest vs pressed keycaps: the press panel's scale/offset/shadow cut.
- `demo/motion/tokens.png` — the token curve plots; the token table below is those pairs.
- `demo/motion/presence-and-paths.png` — presence enter/exit/revive and travel paths; the row and overlay transitions.
- `demo/kit/shell-dark.png`, `demo/kit/shell-light.png` and `crates/rune-kit/examples/shell.rs` — the proto's frame: rune-kit `SplitView` shell (sidebar of label rows, toolbar title, framed content cards), not a hand-rolled layout.
- `demo/settings-dark.png` / `demo/settings-light.png` — the reduce-motion / animation-speed settings; the proto's reduced variant mirrors that switch.
- `crates/rune/examples/growth_reorder.rs` — growth-stack reorder (the reflow panel).
- `crates/rune/examples/expressive_press.rs` — press feedback (the press panel).
- `crates/rune-motion/examples/curves.rs` — the token plots behind `demo/motion/tokens.png`.

## Tokens: ChatMux roles mapped onto Rune's presets

One source of truth; the durations live in Rune, so a token edit lands everywhere.

| Role | Token | Duration / bounce | Used by |
| :--- | :--- | :--- | :--- |
| Fast control feedback (hover fills, indicators) | `motion::SNAP` | 0.25 s / 0 | `design::motion::FAST` |
| Default state change | `motion::SETTLE` | 0.3 s / 0 | `design::motion::NORMAL` (also the shell's `PaneMotion`) |
| Layout reflow (rows slide into a gap, containers resize) | `motion::REFLOW` | 0.4 s / 0 | `design::motion::REFLOW`, `Motion::row` |
| Surface travel (drawers, sheets, pages) | `motion::GLIDE` | 0.32 s / 0 | `design::motion::SURFACE` |
| Press / confirmation release | `motion::POP` | 0.25 s / 0.15 | `design::motion::PRESS`, `Motion::control` |
| Row enter/exit presence | `Transition::offset(0,8) + opacity` | SETTLE pair, exit shorter | `Motion::row` |
| Panel/overlay | `Transition::scale(0.96)` (fades too) | SETTLE pair | `Motion::overlay` |
| Page/room switch crossfade | `Transition::opacity()` | SETTLE pair | `Motion::page` |

## Reduced motion

Law `motion_reduced_disables_nonessential` (`spec/LAWS.bend`): under reduced
motion a non-essential motion lands at once; essential feedback keeps its
duration.

**Laws → Rust map:**

- `motion_reduced_disables_nonessential` → `app_ui::design::motion::duration`
  (`design/motion.rs`), called from `resolve` inside `Motion::new`. Proof:
  `def Laws.motion_reduced_disables_nonessential(duration)` in `spec/PROOF.bend`.
  `Motion`'s fields are private, so an unresolved spring is unnameable:
  `Motion::new(cx.is_reduced_motion())` collapses the non-essential reflow
  spring to `Spring::NONE` while the essential control spring (colour) keeps
  `POP`. Presence transitions pass through: the runtime splits their classes
  under reduced motion itself (README:66), so a helper must not double-resolve.
- The rest of the module is pure visuals: **no state rule changed**.

## Prototype

`examples/proto_motion.rs`: five panels (hover/press, list rows, overlay,
reflow, page switch) looping on staggered periods inside a rune-kit shell, so
one keyframe catches several panels mid-flight. The loops fire at
`FIRST_TOGGLE` (0.05 s) because frame 0 is the initial mount and never
animates; screenshots are taken at `--at 0.1` (keyframe), mid-flight for every
panel. `rune-kit` is a `[dev-dependencies]` entry at the same rev `8b877aa` —
the shell is proto-only until a ticket integrates it into the real screens.

- Windowed: `cargo run -p app-ui --example proto_motion`.
- Keyframes: `cargo run -p app-ui --example proto_motion -- --snap-motion gallery --snap out.png --at 0.1`.

## Screenshots

Written to `target/ux/` by the example (best effort; skipped without a
headless GPU):

| File | Shows |
| :--- | :--- |
| `T-39-motion-gallery-dark-1440x900.png` | Gallery mid-flight, dark, 1440×900 |
| `T-39-motion-gallery-light-1440x900.png` | Gallery mid-flight, light, 1440×900 |
| `T-39-motion-gallery-dark-1024x640.png` | Gallery mid-flight, dark, 1024×640 |
| `T-39-motion-gallery-light-1024x640.png` | Gallery mid-flight, light, 1024×640 |
| `T-39-motion-reduced-dark-1440x900.png` | Reduced variant: travel instant, fades kept, dark |
| `T-39-motion-reduced-light-1024x640.png` | Reduced variant, light, 1024×640 |

At the keyframe: the press button is mid-shrink, a new row is half-faded in
over its 8 pt slide, the overlay panel is mid-scale-in, the reflow rows are
between slots, and the page crossfade shows both pages dissolved. The reduced
variant shows the same end state with travel already landed.