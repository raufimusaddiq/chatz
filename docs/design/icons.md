# T-43 — Icon set

Crisp, consistent icons replace text labels and emoji glyphs. Everything ships
through Rune's own icon pipeline; nothing is hand-rolled.

## What Rune offers (pinned rev `8b877aa`)

- `rune::Icon { name, view, body }` (`rune-text/src/icon.rs:23-27`): an SVG
  body inside a square viewBox, drawn in its element's colour.
- `rune::icon(&Icon, size)` (`rune/src/el.rs:312-320`): a square `El`,
  "tinted with `.color()`"; `El::color` writes the icon tint
  (`rune/src/el/text.rs:650-668`).
- Monochrome (`currentColor`) bodies rasterize into the glyph atlas and take
  the element colour (`rune-text/src/icon.rs:189-207`, `286-388`).
- Bodies that name their own colours (`fill="#`, `stroke="#`,
  `stop-color="#`) rasterize in colour via resvg, with `currentColor` parts
  taking the element colour (`rune-text/src/icon/color.rs:1-7`,
  classify `136-155`, rasterize `162-178`). `El::icon_one_color` draws such a
  body as its silhouette (`rune/src/el/visuals.rs:94-101`).
- `ImageCache::svg(bytes, size_pt, scale)` (`rune-image/src/lib.rs:272-280`)
  with `El::pixels` (`rune/src/el/visuals.rs:210-223`): async decode plus mip
  chain. Checked as the ticket asked: SVG support lives behind Rune's default
  `svg` feature (`rune/Cargo.toml`), but the `ImageCache` path has **no theme
  tint** — tinting exists only on the `Icon` path. Decision: every icon goes
  through `rune::icon`; `ImageCache::svg` stays reserved for photos/avatars.
- An icon-swap hook exists for alternate sets (`rune-text/src/icon.rs:40-57`);
  unused, but there if the user ever wants one.
- Tokens: `tok::theme` (`rune-core/src/tok.rs:148-208`), `space` S1..S6
  (`11-16`), `radius` SM/MD/LG (`18-21`), `type_` (`136-143`).

## What we use

- `crates/app-ui/src/design/icons.rs`: `Icon` enum (35 variants) with `ALL`,
  `glyph()`, `label()` and `element(size, color)`. One `icon_set!` table maps
  variant → name, caption, viewBox side, asset file; statics come from
  `include_str!` of the bundled SVG.
- `crates/app-ui/assets/icons/`: the 35 bundled SVGs (30 Lucide + 5 brand
  marks) + `LICENSE` (lucide-static 1.88.0, ISC).
- `crates/app-ui/examples/proto_icons.rs`: the gallery — windowed
  (`cargo run -p app-ui --example proto_icons`) or headless
  (`-- --snap-all`) into `target/ux/`.

## Decisions

- Set: **Lucide** (ISC) for UI glyphs; official brand marks for platforms.
- lucide-static 1.88.0 dropped `smiley`; `Smiley` uses `smile.svg`.
- Mappings: Clear/Close = `x`; Minimize/Maximize = `minus`/`square`;
  Mute/Unmute = `bell-off`/`bell` (chat notification mute); Logs = `folder`;
  Retry = `rotate-cw`; double check = `check-check`; Error = `circle-alert`.
- Brand marks: official files, **unmodified** (sources below). All five
  classify as colour icons, so resvg draws their own palettes; the element
  colour only sets their alpha, which keeps `.color()` safe on badges.
- `view` is the root SVG's width attribute where it has one — that is the
  nested-viewport side `rasterize` wraps the body in (`color.rs:166-168`) —
  else the viewBox side (whatsapp 175.216 and messenger 800 have no width/
  height on their root, so the nested svg defaults to 100%).
- Gallery: one captioned card per icon (t.card fill + t.card_border hairline,
  mirroring the demo's inset chips), icons at 16/20/24 pt tinted `t.text`;
  brand marks keep their palette.
- **No state rule changed**: pure visuals; `spec/LAWS.bend` untouched.

## Brand sources and guidelines

| Platform    | Bundled file     | Source |
| ----------- | ---------------- | ------ |
| Telegram    | `telegram.svg`   | https://telegram.org/img/t_logo.svg (official press logo: gradient disc + paper plane) |
| WhatsApp    | `whatsapp.svg`   | https://commons.wikimedia.org/wiki/Special:FilePath/WhatsApp.svg (official mark: gradient-green bubble + handset) |
| Slack       | `slack.svg`      | https://commons.wikimedia.org/wiki/Special:FilePath/Slack_icon_2019.svg (official four-colour mark) |
| Instagram   | `instagram.svg`  | https://commons.wikimedia.org/wiki/Special:FilePath/Instagram_logo_2022.svg (official gradient camera) |
| Messenger   | `messenger.svg`  | https://commons.wikimedia.org/wiki/Special:FilePath/Facebook_Messenger_logo_2020.svg (official gradient bubble + bolt) |

Guidelines: each brand kit allows the mark unmodified on a plain background at
small sizes with clear space around it. We draw the marks as-is (no recolor,
no crop) at 16/20/24 pt; clear space comes from the card padding
(`space::S2`) and row gap (`space::S2`). No lettermark fallback was needed.
Lucide: https://lucide.dev, `lucide-static@1.88.0` (ISC), `LICENSE` bundled
beside the icons.

## Token values used

`space::S1` 4 / `S2` 8 / `S3` 12 / `S6` 24; `radius::MD` 8;
`type_::SECTION` 11.5/600 captions, `type_::TITLE` 13/600 header. Colours
from `tok::theme`: dark `text` oklch(0.955 …) / `text_secondary` oklch(0.72 …);
light `text` oklch(0.225 …) / `text_secondary` oklch(0.5 …); `card` and
`card_border` per appearance. Icons draw in `t.text` on `t.card`: ≥ 4.5:1 in
both appearances (icons only require 3:1).

## Demo screens followed

- `demo/opencode/sidebar-status.png` and `demo/kit/shell-dark.png`: icon +
  label sidebar rows, coloured lettermark chips, status dots, inset rounded
  cards with a soft border — the gallery card style copies that. Later
  integration should use rune-kit's shell
  (`crates/rune-kit/examples/shell.rs`, `crates/rune-kit/src/shell/sidebar.rs`)
  instead of the hand-rolled layout in `lib.rs`.
- `demo/settings-dark.png` / `demo/settings-light.png`: token usage; our
  theme stays `rune::tok`'s, extended not duplicated.
- Motion and fx: untouched — this ticket adds no state and no animation.

## Screenshots

`target/ux/t43-icons-{dark,light}-{1440x900,1024x640}.png`, produced by
`cargo run -p app-ui --example proto_icons -- --snap-all`.