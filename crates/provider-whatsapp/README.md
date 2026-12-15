# provider-whatsapp

Native WhatsApp provider over [`whatsapp-rust`](https://crates.io/crates/whatsapp-rust)
pinned at `0.8.0` (T-49). It is the default WhatsApp backend as of T-50; the
Go sidecar remains selectable as a fallback through stored settings or
`CHATMUX_WHATSAPP_BACKEND=sidecar` (unknown values fall back to native).

It implements `chat_core::ChatProvider`, so `send_text` and `send_file` need a
`ConnectedToken` (L4). Like the other native providers, the UI holds cheap
`WhatsAppProvider` handles and a bounded `tokio::sync::mpsc::channel(256)`
command channel; a worker runs the client and emits owned `ProviderEvent`s
upward (`room_upserted`, `message_received`, `contact_upserted`, `typing`,
`sync_progress`, `send_ack`, media and avatar events).

## Session storage

`WhatsAppConfig::session_path` is `<app data dir>/wa-native.sqlite`
(`%APPDATA%\ChatMux` on Windows, `$XDG_CONFIG_HOME/ChatMux` or
`~/.config/ChatMux` elsewhere), never in the repository and never logged.
A stored session reconnects without pairing; a fresh store — or one a sign-out
or re-link deleted — waits for a QR scan (`wa_native_session_reuses` /
`wa_native_fresh_pairs`). Sign-out also clears the `-wal` and `-shm` siblings.

## Behavior

- QR pairing and QR relink, relink/logout with the same cleanup rules as the
  sidecar.
- History sync (bootstrap + recent window completion), on-demand history fetch
  with the same throttle, receipts, typing, app-state sync, pins, mutes,
  archives, groups, contacts, avatars, media download/upload.
- Logs redact phone numbers, JIDs, QR payloads, base64 blobs and tokens.

The Settings screen lists `wa-native.sqlite` under **App data**; sidecar data
(`whatsapp.db`) is only used by the fallback backend.

## Checks

No unit tests. Run the gate:

```powershell
cargo xtask check
```

or just this crate's smoke:

```powershell
cargo run -p provider-whatsapp --example whatsapp_smoke
```

`examples/pairing_qr.rs` is a manual QR spike that needs the network and is
not part of the gate.
