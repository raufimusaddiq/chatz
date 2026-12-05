# provider-telegram (Phase 2)

Native Telegram provider: pure-Rust MTProto via [`grammers`](https://crates.io/crates/grammers-client)
0.12. It implements `chat_core::ChatProvider`, so `send_text` needs a
`ConnectedToken` (L4) and cannot run while the platform is disconnected.

## Credentials (never commit)

Get an `api_id` / `api_hash` from <https://my.telegram.org> (API development
tools). Provide them in either way:

- Environment: `TG_API_ID` and `TG_API_HASH`.
- Config file: `%APPDATA%\ChatMux\telegram.json`

```json
{ "api_id": 123456, "api_hash": "0123456789abcdef0123456789abcdef" }
```

Both the config and the MTProto session (`%APPDATA%\ChatMux\telegram.session`)
are gitignored. The session file contains the login authorization key, so treat
it as a secret too. Delete it to force a fresh login.

## Login flow

1. On start the worker opens the session and calls `is_authorized`.
   An authorized session emits `AuthChanged(Connected)` and reconnects directly.
2. Otherwise it emits `AuthChanged(WaitingForPhone)`.
3. `AuthInput::Phone` -> `request_login_code` -> `WaitingForCode`.
4. `AuthInput::Code` -> `sign_in`; if Telegram asks for 2FA ->
   `WaitingForPassword`.
5. `AuthInput::Password` -> `check_password` -> `Connected`.

Every transition is a `chat_core::AppAction::AuthInput` through
`AppState::reduce`, which calls `chat_core::auth::next_auth`. That function is
one-to-one with the Bend law in `spec/LAWS.bend`:

| Law | Rust item |
| --- | --- |
| `auth_phone_requests_code` | `auth::next_auth(WaitingForPhone, Phone)` |
| `auth_code_requests_password` | `auth::next_auth(WaitingForCode, Code)` |
| `auth_password_connects` | `auth::next_auth(WaitingForPassword, Password)` |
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

## Session storage

`FileSession` implements `grammers_session::Session` over a JSON snapshot of
`SessionData` (home DC, DC options, cached peers, update state). It is written
after every mutation and read on start. This avoids linking a second bundled
SQLite (`libsql`) next to chat-core's rusqlite; the two define the same C
symbols and fail at link time on Windows.

## Checks

No unit tests. Run the gate:

```powershell
powershell -File spec/check.ps1
```

or just the auth/runtime check:

```powershell
cargo run -p provider-telegram --example auth_flow_smoke
```

A real phone/OTP login cannot be completed headlessly (it needs a code from
your Telegram app). The smoke example proves the reducer state machine and the
`ConnectedToken` send wiring without touching the network.
