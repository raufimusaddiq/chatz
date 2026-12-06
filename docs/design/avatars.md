# Avatars (T-45) — design note

Profile photos, group/channel pictures and the platform badge. Component:
`crates/app-ui/src/design/avatar.rs`; policy: `crates/chat-core/src/avatar.rs`;
gallery: `crates/app-ui/examples/proto_avatar.rs` (`-- --shots` writes the PNGs,
no args opens the window).

## Design reference (what we followed)

Rune's own demo, `demo/` in the pinned checkout (rev 8b877aa):

- `demo/kit/shell-dark.png`, `demo/kit/shell-light.png` — sidebar rows with a
  leading avatar chip, inset rounded selected card, soft card border. We use
  rune-kit's `Sidebar`/`SidebarSection`/`SidebarRow` for the gallery sidebar
  instead of a hand-rolled column (`rune-kit/src/shell/sidebar.rs:34,47,247`;
  the row's avatar slot is a 16 pt leading element, `sidebar.rs:380`).
- `demo/opencode/home.png` — colored lettermark chips (single white letter on a
  saturated fill) and status dots. The badge borrows the chip idea: a small
  mark on a corner disc; the online dot is that dot style.
- `demo/settings-dark.png`, `demo/settings-light.png` — grouped cards and the
  Auto/Light/Dark control: theme track (T-37); the gallery only consumes
  `cx.system_dark()` and `rune::tooling --theme` for its two renders.
- `demo/light/chat.png` — rune-light in a chat UI: not used here, noted for the
  integration ticket.

## What Rune ships (file:line at rev 8b877aa) and what we use

- `ImageCache::load / file / rgba` — `rune-image/src/lib.rs:259,294,310`;
  `Image::pixels` — `rune-image/src/lib.rs:83`; `Pixels::size` —
  `rune-image/src/pixels.rs:120`. We use `ImageCache::load` in `setup` with the
  bundled test PNGs (`crates/app-ui/assets/avatars/*.png`, no network) and hand
  the decoded `Pixels` to the component.
- `El::pixels` (scaled into the rect, clipped to the corner radius — a circle
  at `radius = size/2`) — `rune/src/el/visuals.rs:215`; `El::radius` —
  `visuals.rs:19`. The photo path is exactly `pixels` + `radius`.
- `El::pin` — `rune/src/el/layout.rs:575`: badge at the bottom-right corner,
  online dot at the bottom-left rim.
- A11y: `El::description` — `rune/src/el/a11y.rs:115` ("Group avatar: …"),
  `a11y_hidden` — `a11y.rs:221` for the decorative initials.
- rune-kit `Kit::neutral(dark)` — `rune-kit/src/tokens/neutral.rs:17` for the
  gallery chrome; app chrome stays on `rune::tok::theme` (as `lib.rs` does).
- OS appearance: `cx.system_dark()` (same call the real view uses) plus Rune's
  `--theme dark|light` tooling flag (`rune/src/tooling/args.rs:16`).

Nothing hand-rolled that Rune ships: decode, clipping, pinning, a11y labels and
the sidebar rows are all Rune/rune-kit.

## Decisions and token values

- Circle, not the demo's rounded square, for the photo/initials face: the ticket
  and the existing room rows (`lib.rs` avatar, 36 pt circle) are circles; the
  demo's square chips stay the sidebar's 16 pt lettermark look.
- Platform badge = T-43's brand mark (`design::icons::Icon::element`) on a
  small surface-coloured disc (`theme.bg`), pinned top-right, so the logo reads
  on any photo; skipped below 32 pt: the chip would cover the whole face.
  Manager review moved the badge to the top-right and put presence on the
  bottom-right rim (`0.28 * size`, min 6, 1 pt `theme.bg` ring); the two coexist.
- Online dot: bottom-right rim. Slot only — who is online is the integration
  ticket's call.
- Initials: first letter of up to two words, centred both ways, font
  `0.4 * size` clamped to 8-22 pt at weight 500, FNV-stable colour ramp
  (`initials_color`, same hash as the current rows). Channels and groups draw
  initials too (T-43 ships no group glyph). While `Pixels` is still empty
  (decode in flight) the initials stay visible; a failed fetch (`mark_failed`)
  keeps initials forever. Never a broken image. Initials discs are flat; the
  0.5 pt surface ring is a photo affordance only.
- Queue (`AvatarQueue`): a version becomes known only through `confirm` (a
  successful fetch), so failures are retryable with doubling backoff
  (`mark_failed`, 8 ticks base, capped); owners unseen for `RETAIN_TICKS`
  (64) ticks are dropped, bounding the known set. In-flight duplicate fetches
  are the media service's problem (it dedups by key).
- Avatar downloads are checked before publishing: the 512 KB cap, then an
  image MIME when the platform gives one, else magic-byte sniffing
  (`media::sniff_image_extension`). An unchecked file never reaches the cache.
- Signed URLs (WhatsApp/IG) never log: `AvatarRef`'s `Debug` redacts a URL that
  carries a query string.

## Laws (law-first)

`spec/LAWS.bend`: `avatar_version_refresh`, `avatar_fetch_visible_only`,
`avatar_fallback_initials`; proofs in `spec/PROOF.bend`
(`ALL PROOFS CHECK`). Mirrors: `chat_core::{avatar_needs_fetch, avatar_budget,
avatar_face}`, tagged 1-to-1. Callers: `AvatarQueue::tick` (poll, app-ui) for
the first two, `design::avatar::Avatar::build` for the third. Runtime check:
`crates/chat-core/examples/avatar_smoke.rs`.

## Screenshots

`target/ux/45-dark-1440x900.png`, `45-light-1440x900.png`,
`45-dark-1024x640.png`, `45-light-1024x640.png`
(`cargo run -p app-ui --example proto_avatar -- --shots`). The failed-picture
case (Mina Meta) is its own consistent row at every size.

## Deferred (noted for the integration ticket)

Provider photo sources (TG dialog/user photos, WA `GetProfilePictureInfo`,
Slack `image_48/72`, IG/Messenger thread pics), the avatars table (T-36's rooms
table not merged: keep a separate table when it lands), the `AvatarRef` field on
`Room`/sender info, feeding `AvatarQueue::confirm`/`mark_failed` from the media
service's events, and wiring the component into the real room list, header and
bubbles.