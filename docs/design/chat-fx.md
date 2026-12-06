# T-42 — Chat micro-interactions (design note)

Components: `crates/app-ui/src/design/chat_fx.rs`, wired by the gallery
`crates/app-ui/examples/proto_chat_fx.rs` (`--shots` writes the PNGs below).
The conversation view integrates them later; nothing in `lib.rs` changed beyond
the single `pub mod design;` line.

## What Rune offers (pinned rev `8b877aa`) and what we use

| Rune | Where | Use |
| --- | --- | --- |
| Presence fade on mount/unmount | `rune/src/el/motion.rs:192-215` | The hover action bar's entrance and exit: the caller mounts it while the row is hovered (`El::on_hover_change`, `rune/src/el/layout.rs:687`); the default 0.2 s/0.15 s fade is the whole effect. |
| Keyed sequence replay | `rune/src/el/motion.rs:273-278`, `rune-motion/src/looping.rs:61-70,126-129` | Unread badge pop and highlight flash: a new key replays the finite sequence; it holds its last pose, and reduced motion lands it at the calm pose. |
| Wall-clock opacity loops | `El::cycle` (`rune/src/el/visuals.rs:561-564`), `Cycle` (`rune-motion/src/cycle.rs`) | Typing indicator: three dots, one period, phases a third apart; reduced motion holds `still` instead of pulsing. |
| Slide-in transitions | `Transition::push(edge)` (`rune-motion/src/transition.rs:217-221`) | Jump-to-latest pill: in from the bottom edge, out through the top, fading; the runtime splits its classes under reduced motion. |
| Sticky headers | `El::sticky_top` / `El::stuck_shadow` (`rune/src/el/sticky.rs:46,88`), as `rune/examples/sticky.rs` and `demo/sticky-headers.png` | Date separator: holds to the viewport top, hairline shadow once stuck. |
| Scroll back | `Tx::scroll_to_bottom` (`rune/src/el/tx/scroll.rs:84`) | The pill's press. |
| Stretching washes | `El::pin` (`rune/src/el/layout.rs:572-584`) | The flash wash pinned over the bubble's padding box. |
| Motion tokens | `crates/app-ui/src/design/motion.rs` (T-39) | `Motion::control` on every button (hover/press fills on `PRESS`), `Motion::overlay` on the picker (scale 0.96 + fade), and the new `Motion::swap` (colour on the control spring) on the status ticks. |
| Colour emoji | `rune-text/src/tests.rs:379-394` | The six quick reactions ride the system colour emoji font; no asset, no hand-drawn glyphs. |

## Decisions

- **Two new laws.** `unread_badge_pop_only_on_change` and
  `unread_badge_pop_on_change` (`spec/LAWS.bend`) — the pop replays only when
  the count changed; `badge_replays` is their mirror, called from
  `unread_badge` (which keys the badge by the shown count, so an unchanged
  count keeps the same element and never replays). The tick order
  (clock → check → double check → blue) is chat-core's proven `transition_status`
  lattice (L1), so `status_ticks` only maps status to glyph and can never
  regress on its own. Everything else is pure visuals: **no state rule changed**
  for the hover bar, picker, typing dots, pill, flash or sticky header.
- **Reduced motion needs no branch here.** The loops hold `still`, the finite
  sequences land at their final pose, `Transition::push` splits its classes in
  the runtime, and the only essential feedback (button colours) keeps its
  curve through `Motion`. That is the T-39 law applied, not re-proved.
- **Read ticks lightened.** Read draws only on an own bubble (the accent
  fill), so its ink (`chat_fx::read_ink`) is `accent_link` mixed 60 % toward
  white: still blue, and measured at 3.28:1 (dark) / 3.24:1 (light) on the
  fill — the gallery's `--shots` fails the run below 3:1, so the pair stays
  measured. The raw accent was 2.75:1 and failed.
- **The flash is a wash, not a bubble animation.** A pinned accent wash
  (alpha 0.8, halved again mid-fade by the sequence) fades out over 1.2 s,
  mounted only while a flash is active so an idle chat never tints;
  animating the bubble itself would dip the text too. A new `generation`
  replays it via the key.
- **The badge lives on inbox rows and the jump pill**, never inside a bubble.
  It carries the held pop generation: `badge_replays(prev, count)` bumps the
  generation (a new key, the pop replays) only when the count changed, so the
  mirror decides the replay instead of a dead branch.
- **Copy icon.** The action bar needs a fourth glyph; T-43's set had none, so
  `assets/icons/copy.svg` (Lucide, ISC) joins the set as `Icon::Copy`.

## Token values

- Typing dots: 6 pt discs, `text_muted`; period 1.2 s, phase `i/3`,
  stops `[(0.0, 0.25), (0.4, 1.0), (0.8, 0.25), (1.0, 0.25)]`, `still` 0.55.
- Badge pop: beats at 0.0 s (scale 0.6, opacity 0.35), 0.14 s (scale 1.12,
  opacity 1), 0.28 s (scale 1) — the overshoot past full size is the pop.
- Flash: wash `accent` at alpha 0.8, opacity 1 → 0 over 1.2 s, bubble radius
  (`theme::BUBBLE_RADIUS`, 16 pt).
- Action bar: 28 × 28 pt buttons, radius 7, 15 pt icons, gap 4 pt (S1);
  hover `surface3`, press `border`.
- Picker: 30 × 30 pt buttons, radius `kit.radius.lg`, padding S1, 16 pt emoji,
  card `surface3` + 1 pt `border` + soft shadow; enters on `Motion::overlay`.
- Pill: 30 pt tall, radius 15, padding S3, 14 pt chevron, `text_xsmall_medium`
  label on `accent_fill` with white ink.
- Ticks: 13 pt glyphs; ink `text_muted` (sending/sent/delivered),
  `read_ink` = accent lightened 60 % (read, measured ≥ 3:1), `danger`
  (failed).
- Date separator: fills the card surface (`kit.c.layer_01`), hairlines
  `border`, stuck shadow y 1 / blur 8 at black 25 %.
- Spacing and radii: `design::theme::spacing` and the kit's, never new values.

## Screenshots (`target/ux/`, written by `--shots`, all 0.6 s in)

- `42-dark-1440x900.png`, `42-light-1440x900.png`, `42-dark-1024x640.png`,
  `42-light-1024x640.png` — the gallery in both themes at both sizes.
- `42-scene-hover.png` — the action bar over a hovered message.
- `42-scene-picker.png` — the quick-reaction picker open.
- `42-scene-pill.png` — the jump-to-latest pill.
- `42-scene-flash.png` — the highlight wash mid-fade on message 1.
- `42-scene-read.png` — the read (blue) ticks.

## Demo screens followed

- `demo/sticky-headers.png` + `rune/examples/sticky.rs` — the sticky date
  separator's hold and stuck shadow.
- `demo/light/chat.png` — chat bubble sizes, radii and the inset card the
  gallery reuses.
- `demo/opencode/*.png` — the framed content card and status dots the control
  column follows.
- `demo/motion/*` + `rune-motion/examples/curves.rs` — the token table behind
  `design::motion` (unchanged; the components consume it).
