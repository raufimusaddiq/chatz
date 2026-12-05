# app-ui (Phase 1 Rune skeleton)

Native GPU UI for ChatMux, built on [`anomalyco/rune`](
https://github.com/anomalyco/rune) pinned at
`8b877aa2bb055a26a9f53d7021f3afb414b2c6a0`.

Three columns: platform sidebar, virtualized room list (`El::virtual_rows`
+ `GrowthSpec`), and a chat area with a native `TextEdit` composer and
`El::system_material`. Telegram is served by the real native provider (`provider-telegram`) when
`TG_API_ID`/`TG_API_HASH` (or `%APPDATA%\ChatMux\telegram.json`) are set;
otherwise the Telegram pane shows how to configure them. WhatsApp, Instagram
and Slack still use the mock provider. Sends and provider events cross bounded
`tokio::sync::mpsc::channel(256)` channels.

### Telegram auth

Selecting the Telegram platform while disconnected shows the auth panel: a
native `TextEdit` for the phone number, then the login code, then the 2FA
password. Each submit is reduced through `AppState::reduce(AppAction::AuthInput)`
and forwarded to the provider. A persisted session reconnects on restart.

## Run

```powershell
$env:TG_API_ID='123456'
$env:TG_API_HASH='...'
cargo run -p app-ui
```

Without credentials the app still starts and the Telegram pane explains the
missing config. The session and SQLite cache live under `%APPDATA%\ChatMux`.

Expected: a 1280x800 dark window with the Telegram sidebar selected, two
rooms, seeded messages, and a working composer. Type in the field and press
Enter (or click Send): the message appears immediately as "sending", then
advances to sent -> delivered -> read.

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

Both write PNGs under `target/` and print rune's frame statistics.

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
