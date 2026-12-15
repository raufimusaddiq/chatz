# provider-telegram (Phase 2)

Native Telegram provider: pure-Rust MTProto via [`grammers`](https://crates.io/crates/grammers-client)
0.12. It implements `chat_core::ChatProvider`, so `send_text` needs a
`ConnectedToken` (L4) and cannot run while the platform is disconnected.

## Credentials (never commit)

End users only do phone -> code -> (optional 2FA). Release builds bake the
developer's app `api_id` / `api_hash` in at build time from the build
environment:

```powershell
$env:CHATZ_TG_API_ID   = "..."
$env:CHATZ_TG_API_HASH = "..."
cargo build --release -p app-ui
```

`TelegramConfig::load` resolves in this order and validates without panicking:

1. Runtime env `TG_API_ID` / `TG_API_HASH` (debug-only developer override).
2. `%APPDATA%\ChatMux\telegram.json` (`$XDG_CONFIG_HOME/ChatMux` or
   `~/.config/ChatMux` elsewhere): `{ "api_id": 123456, "api_hash": "..." }`
   (debug-only).
3. Compile-time `option_env!("CHATZ_TG_API_ID") / option_env!("CHATZ_TG_API_HASH")`,
   baked into the binary.

A release build skips 1 and 2 entirely: only the baked pair is read, so a stray
env var or file cannot replace the release identity. The smoke proves both
modes through the pure `resolve_source` resolver.

If a source is invalid (non-numeric or non-positive id, empty hash) the error
names the source and never prints the hash. With nothing configured the error
says the build has no Telegram app credentials; the auth panel shows that only
in builds without baked values. With baked values the panel goes straight to the
phone number and never mentions `api_id` / `api_hash`.

Nothing is written into tracked files: no `build.rs`, no `.cargo/config.toml`
`[env]`. The values come from the release build environment (or CI secrets).

Both the config and the MTProto session (`%APPDATA%\ChatMux\telegram.session`)
are gitignored. **The session equals full account access**: it holds the MTProto
authorization key, so anyone who can decrypt it can act as the account. It is
now encrypted at rest with the OS secret store and written atomically
(temp + fsync + rename). Delete it to force a fresh login.

- **Windows:** DPAPI user scope (`CryptProtectData`) via the maintained,
  safe `windows-dpapi` crate, wrapped by the shared `session-crypto` crate.
  No raw FFI lives in provider crates; they are `#![forbid(unsafe_code)]`.
- **Linux/macOS:** a random 256-bit key is stored in the OS keychain with the
  `keyring` crate (Secret Service on Linux, Keychain on macOS) and the file is
  encrypted with XChaCha20-Poly1305 (`chacha20poly1305`).

An existing plaintext session is migrated once on first start: it is read,
validated as a JSON object, re-encrypted, and replaced in place. A decryption
failure, an unrecognised file, or an encryption mistake is a hard error and
never wipes the session. Key material is never printed by `Debug` or logs.

## Login flow

1. On start the worker opens the session and calls `is_authorized`.
   An authorized session emits `AuthChanged(Connected)` and reconnects directly.
2. Otherwise it emits `AuthChanged(WaitingForPhone)`.
3. `AuthInput::Phone` -> `request_login_code` -> `WaitingForCode`.
4. `AuthInput::Code` -> `sign_in`; if Telegram asks for 2FA ->
   `WaitingForPassword`.
5. `AuthInput::Password` -> `check_password`; the input itself does **not**
   connect. Only the provider's confirmed `AuthChanged(Connected)` moves the
   slot, so no `ConnectedToken` exists before Telegram accepts the password.

Every transition is a `chat_core::AppAction::AuthInput` through
`AppState::reduce`, which calls `chat_core::auth::next_auth`. That function is
one-to-one with the Bend law in `spec/LAWS.bend`:

| Law | Rust item |
| --- | --- |
| `auth_phone_requests_code` | `auth::next_auth(WaitingForPhone, Phone)` |
| `auth_code_requests_password` | `auth::next_auth(WaitingForCode, Code)` |
| `auth_password_waits` | `auth::next_auth(WaitingForPassword, Password)` (stays waiting) |
| `auth_input_connected_only_if_connected` | every `AuthInput` arm: no input reaches `Connected` |
| `auth_phone_ignores_code` / `auth_code_ignores_phone` / `auth_password_ignores_code` | mismatch arms of `next_auth` |
| `auth_error_retries_phone` | `AuthState::Error` arm of `next_auth` |
| `auth_connected_terminal` / `auth_disconnected_ignores` | terminal arms of `next_auth` |

## Runtime shape

- Bounded `tokio::sync::mpsc::channel(256)` in both directions:
  `TelegramCommand` (UI -> worker) and `ProviderEvent` (worker -> UI).
- Updates map to `room_upserted`, `message_received`,
  `message_status_updated` (send ack + read receipt) and `typing`.
- The UI thread owns `AppState` and `Store`; it persists each
  `message_received` through the idempotent SQLite upsert (L2) before reducing.
- `fetch_history` pages `client.iter_messages` into the same event channel, so
  older messages also land in SQLite.
- The sender map (room -> `PeerRef`) lives on the worker; the UI only holds a
  bounded command sender. No `Arc<Mutex<AppState>>`.
- **Archived chats:** `iter_dialogs` pages the main folder only, so the worker
  runs a second raw `messages.getDialogs` pass for folder 1 (Archive) and maps
  every dialog it returns with `archived = true` into `chat-core` rooms. The
  pass pages with a cursor (date/id/peer of the page's oldest message) and
  ends on a short, final or `DialogsNotModified` page (laws
  `archive_pass_always_archives` / `archive_pager_*` in `spec/LAWS.bend`).

## Session storage

`FileSession` implements `grammers_session::Session` over a JSON snapshot of
`SessionData` (home DC, DC options, cached peers, update state). The snapshot is
encrypted at rest (see above) in a `CHMXTGS1` container that also records the OS
backend; a file from another OS key store fails with a clear message instead of
being misread. It is written after every mutation via a sibling temp file +
`sync_all` + atomic rename, and read on start (only a missing file starts
empty; any other read error aborts rather than overwriting the real login).
This avoids linking a second bundled SQLite (`libsql`) next to chat-core's
rusqlite; the two define the same C symbols and fail at link time on Windows.

## Checks

No unit tests. Run the gate:

```powershell
cargo xtask check
```

or just the provider checks:

```powershell
cargo run -p provider-telegram --example auth_flow_smoke
cargo run -p provider-telegram --example session_encryption_smoke
cargo run -p provider-telegram --example dialog_sync_smoke
```

A real phone/OTP login cannot be completed headlessly (it needs a code from
your Telegram app). The smoke example proves the reducer state machine and the
`ConnectedToken` send wiring without touching the network.
