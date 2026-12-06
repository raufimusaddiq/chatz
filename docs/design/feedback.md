# T-41 — Feedback: toasts, skeletons, progress, empty states

The app always tells the user what's happening. Module:
`crates/app-ui/src/design/feedback.rs`; gallery:
`cargo run -p app-ui --example proto_feedback` (windowed), `-- --snap-all`
(headless stills).

## What Rune offers (pinned rev `8b877aa`)

- `rune_kit::ToastStack<O>` (`rune-kit/src/overlays/toast/stack.rs:43`):
  Sonner's machine — per-toast timers (`Running`/`Paused`/`Forever`,
  `stack.rs:62-70`), every timer pauses while the stack is expanded, a press
  is held or the window hides (`stack.rs:12-14`, `186-187`), a re-shown copy of
  the front toast coalesces in place and pulses (`stack.rs:258-273`),
  `VISIBLE = 3` (`stack.rs:31`).
- `rune_kit::Toast` / `ToastRegion` (`rune-kit/src/overlays/toast/mod.rs:9`,
  `117`): the 320 pt status card (role `status`, `layer_01`, floating
  elevation, move-edge transition) and the bottom-right region (32×48, gap 12).
- `rune_kit::Progress` (`rune-kit/src/feedback.rs:125`): labelled linear bar,
  value label, indeterminate segment that crosses the track
  (`feedback.rs:171-175`).
- `rune_kit::Loader` / `Spinner` (`rune-kit/src/feedback.rs:79`, `20`): the
  ring loader and the radar spinner — researched for the busy row; the screens
  pick per activity kind.
- The shimmer recipe: `rune/src/runtime/paint/slide.rs:1-7` ("how a text
  shimmer is made") + `rune-motion/src/looping.rs:39-50` — `LoopSpec::slide`,
  `Easing::LINEAR` = "constant speed (a shimmer)"; reduced motion holds the
  sweep's midpoint (`looping.rs:181`).
- `rune_fx::Fx::shimmer` (`rune-fx/src/lib.rs:418`, `params.rs` ShimmerParams;
  the "Skeleton shimmer" scene at `rune-fx/examples/gallery/scenes.rs:271`):
  researched, **not used** — it rides the `FxLayer`/`FxRenderer` compositor
  pass (`examples/cursed-settings/src/gfx.rs`), which the app's plain window
  has no. The El slide loop is the same shimmer in the element tree, headless
  and reduced-motion aware for free.
- `rune_kit::Palette` (`rune-kit/src/tokens/kit.rs:23-100`): `layer_01..04`,
  `text_*`, `icon_*`, and `success`/`warning`/`danger`/`info` `StateColors`
  (`kit.rs:7-15`, `80-83`) — the status inks.
- `rune_kit::root` (`rune-kit/src/lib.rs:263`): mounts the toast region as an
  overlay so it pins above the screens.

## What we use

- `ToastDeck` owns one `ToastStack<ToastSpec>`; `show`/`dismiss`/`tick`/`hover`
  step it with the app clock, `build` renders the entries through `Toast` +
  `ToastRegion` (role glyph and ink per kind, description, action button,
  close). Pause-on-hover is `on_hover_change` → `PointerOver`/`PointerLeft`.
- `room_list_skeleton` / `message_list_skeleton`: avatar dots and bars, and
  alternating bubbles, each with the sliding sheen (below).
- `sync_progress`: `Progress` with the platform's label and percentage;
  `None` is indeterminate.
- `empty_state` + `EmptyPreset::{NoChats, NoResults, SignedOut}`: icon, title,
  body and one action.
- Four glyphs inlined in `feedback.rs` (`info`, `triangle-alert`,
  `messages-square`, `user-round`, Lucide ISC bodies in the same shape the
  bundled `assets/icons/*.svg` carry): the app's icon set lacks them.
  `Check`, `Error`, `Search` come from `design::icons`. Promotion into
  `design::icons` is the upgrade path.

## Decisions

- **Bound (`toast_queue_bounded`).** At most `MAX_VISIBLE = 3` toasts —
  Sonner's `visibleToasts`, and rune-kit's own `VISIBLE`; a push past the cap
  dismisses the oldest first. Mirrored by `evict_count` (how many heads go)
  plus the deck's drop loop; proven in `spec/LAWS.bend` (`tq_trim` over a
  four-item queue trims to the newest three) and `spec/PROOF.bend`.
- **Errors persist (`toast_errors_persist`).** An error toast's timer is
  `None` (`ToastTimer::Forever`): it stays until dismissed — close, action or
  the cap — while the others count down `TOAST_SECS = 5` (Sonner's default).
  Mirrored by `auto_closes`.
- **Coalescing is Rune's.** Re-pushing the front toast's role+title pulses it
  instead of stacking (`ToastStack::shown`); the gallery's Retry action
  re-pushes to show it.
- **Peek/shrink stack left out.** `ToastStack::place` (Sonner's collapsed
  stack: lift, scale, hidden contents) is not rendered — every visible toast
  draws at full size in the region's column. ponytail: wire `place()` when a
  screen asks for the collapsed look.
- **Shimmer.** The sheen is a half-width band painted
  `layer_02 → layer_03 → layer_02` (the bar's own colour at the ends, so the
  band has no seams), sliding `[-1, 2]` fractions of its own width at a
  constant speed, period 1.6 s, every sheen in phase (as every Rune spinner
  shares one phase). Stills render at `--at 0.8` (mid-sweep, so the sheen
  shows in the PNGs); under reduced motion the runtime holds the sweep's
  midpoint — both skeletons respect it with no app code.
- **Toast actions carry a message.** `ToastMsg { Retry, Undo, Open }`: the
  deck owns the vocabulary, screens match on it. Three variants cover the
  gallery; add as integration needs.
- **Empty-state icons at 40 pt in `icon_muted`** (3:1 floor), title in
  `text_base`, body in `text_muted` (4.5:1 floor) — kit token floors carry the
  contrast rule, no raw colours.

## Token values

- `MAX_VISIBLE = 3`, `TOAST_SECS = 5.0`, `SHIMMER_PERIOD = 1.6` (s).
- Skeleton: fill `layer_02`; sheen gradient ends at `layer_02`, middle
  `layer_03`; radii 5/6 pt on the text bars, 12 pt on bubbles, full round on
  the avatars.
- Toasts: 16 pt lead icon in the role's `StateColors.icon`
  (`info`/`success`/`warning`/`danger`); region 32×48 from the window's
  bottom-right, 12 apart (rune-kit's own).
- Empty states: icon 40 pt `icon_muted`; title `body_medium` on `text_base`;
  body `ui` on `text_muted`; one `ButtonVariant::Neutral` action.
- Cards (gallery chrome): `layer_01` fill, `border_muted` 1 pt border,
  `radius.lg` — the demo's inset content card.

## Screenshots

`target/ux/t41-feedback-{dark,light}-{1440x900,1024x640}.png`. The seeded
stack shows the bound made visible: four toasts pushed, the oldest (info)
evicted, three remain — the error among them persisting (no timer).

## Demo screens followed

- `demo/kit/shell-*.png`, `demo/opencode/*.png` — inset rounded content cards
  with a soft border, icon+label rows, status-coloured glyphs (gallery cards,
  toast inks, empty-state icons).
- `demo/fx/*` and the rune-fx gallery "extras" scene — skeleton shimmer as a
  sweeping band.
- `demo/settings-dark.png`, `settings-light.png` — grouped cards and the
  token discipline the components read.
- Sonner's `Toaster`/`toast.css` as cited inside `stack.rs` — timers, pause,
  coalescing, `visibleToasts`.

## Laws → Rust map

- `toast_queue_bounded` → `feedback::evict_count` (called from
  `ToastDeck::show`); proof `Laws.toast_queue_bounded`.
- `toast_errors_persist` → `feedback::auto_closes` (called from
  `ToastDeck::show`); proof `Laws.toast_errors_persist`.
- Skeleton loaders, sync progress and empty states: no state rule changed —
  pure visuals plus the runtime's own reduced-motion handling.