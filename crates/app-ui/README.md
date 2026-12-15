# app-ui

Native GPU UI for ChatMux, built on [`anomalyco/rune`](https://github.com/anomalyco/rune)
pinned at `8b877aa2bb055a26a9f53d7021f3afb414b2c6a0`.

The app has a Welcome screen and the main three-column view: platform sidebar,
virtualized room list (`El::virtual_rows` + `GrowthSpec`), chat area with a
native `TextEdit` composer, `El::system_material`, media cards/lightbox, and a
Settings screen (appearance, motion, accounts, notifications, media and
storage, general, data location, about).

All five platforms use real providers:

- **Telegram:** `provider-telegram` (native MTProto via `grammers`).
- **WhatsApp:** `provider-whatsapp` (`whatsapp-rust`, the default);
  `provider-sidecar` + `sidecar-go` remain selectable as a fallback.
- **Slack:** `provider-slack` (`slack-morphism`, browser OAuth).
- **Instagram and Messenger:** `provider-sidecar` + `sidecar-go` (`messagix`).

Sends and provider events cross bounded `tokio::sync::mpsc::channel(256)` channels.
`AppState` is single-owner on the UI thread and changes only through
`AppState::reduce`.

The embedded sidecar is built by `build.rs` (`go build` in `sidecar-go/`) and
included with `include_bytes!`. A missing Go toolchain fails the build with a
clear message.

## Run

```powershell
cargo run -p app-ui
```

Release builds bake the developer's Telegram and Slack app credentials at
build time; debug builds accept runtime env overrides (`TG_API_ID`/`TG_API_HASH`,
`SLACK_CLIENT_ID`/etc., `slack.json`) and `%APPDATA%\ChatMux\telegram.json`.
End users only sign in.

App data lives under `%APPDATA%\ChatMux` (settings, `chatmux.sqlite`, media
cache, Telegram and native WhatsApp sessions); sidecar data and logs live under
`%LOCALAPPDATA%\ChatMux`. The Settings screen shows both with **Open** buttons.

## Headless snapshots

Plain layout snapshot (no input):

```powershell
cargo run -p app-ui -- --snap target/ui-snapshot.png --at 0.6
```

Scripted send, to verify the composer -> `UiCommand` -> provider -> reducer
path and the status progression, while holding real time so the provider's
timers can run:

```powershell
cargo run -p app-ui -- --script crates/app-ui/demo-send.json --realtime --snap target/ui-send.png --at 2.0
```

`cargo xtask check` renders the Welcome and Settings screens headlessly
(`ui_smoke`) and writes PNGs under `target/screens`.

## API notes for this pinned revision

- Mica/Acrylic: `SystemMaterial` only has `Glass` and `Popover` at this rev;
  the root uses `SystemMaterial::Glass`. On Windows and in headless renders
  rune draws the element's fill instead.
- `El::virtual_rows` needs `GrowthSpec` on the same element and a bounded
  scroll viewport (`grow(1.0).min_h(0.0)` on each ancestor).
- Rune's state is `Ui` (the immutable `&AppState` plus the UI-owned
  `TextEdit`/selection). `view` only borrows it; `AppState` changes only in
  `poll`, which drains the bounded channel and calls `AppState::reduce`.

## Build notes

- MSVC toolchain: nothing extra. MinGW/GNU: put `C:\msys64\ucrt64\bin`
  (dlltool) on PATH; `cargo xtask check` prepends it on Windows when it exists.
- Root `Cargo.toml` patches every crate in rune's `[patch.crates-io]` table
  at the same rev; Cargo does not inherit patches from a dependency.
