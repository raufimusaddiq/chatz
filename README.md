# chatz

[![check](https://github.com/raufimusaddiq/chatz/actions/workflows/check.yml/badge.svg?branch=main)](https://github.com/raufimusaddiq/chatz/actions/workflows/check.yml)

A native desktop chat app that puts Telegram, WhatsApp, Slack, Instagram DMs and Facebook Messenger in one window. It is built for Windows first, and also runs on Linux and macOS. It is written in Rust. There is no WebView, Electron or server; the app talks to each platform directly from your PC.

The full design is in [BLUEPRINT.md](BLUEPRINT.md).

## Status

| Phase | What | State |
|---|---|---|
| 0 | Workspace, laws (Bend), `chat-core`, check gate | done |
| 1 | UI skeleton (rune), mock data | done |
| 2 | Telegram (auth, encrypted session [T-8], baked credentials [T-9], dialog sync) | done |
| 3 | WhatsApp Go sidecar, supervision, QR UI (T-4) | done |
| 4 | Search, notifications, tray, Slack (one-click OAuth sign-in, T-17), Instagram + Messenger via the same Go sidecar (T-14, T-18), media, native WhatsApp default backend (T-49, T-50) | done |

477 laws are proven by `cargo xtask check`.

## Install

Download the file for your OS from the
[latest release](https://github.com/raufimusaddiq/chatz/releases/latest) and run
it. You do not need Rust, Go, a separate sidecar, or any environment variables:
the Instagram/Messenger sidecar (also the WhatsApp fallback) is embedded in
the app, and the developer's Telegram and Slack app keys are baked in at build
time.

- **Windows x64:** `ChatMux-<version>-x64.exe` (Inno Setup installer) or the
  portable `chatz-windows-x64.exe`. The app, the embedded sidecar and the
  installer are Authenticode-signed. With the
  `WINDOWS_CERT_*` release-environment secrets the signature uses the official
  code-signing certificate; without them each build is signed by a fresh
  self-signed certificate, so SmartScreen shows *Unknown publisher* unless you
  import `chatz-signing-public.cer` from the release. Never ignore a signature
  warning.
- **Linux x64:** `chatz-linux-x64.tar.gz`. Extract it and run `./chatz/chatz`;
  `chatz.desktop` is included. The usual `wgpu` windowing libraries are needed.
- **macOS:** `chatz-macos-universal-<version>.dmg` (one download; runs natively
  on Apple Silicon and Intel).
  Unsigned for now: right-click *ChatMux.app* -> *Open* the first time.

Every release also ships `SHA256SUMS.txt`; verify a download with
`sha256sum -c SHA256SUMS.txt` (Windows: compare `Get-FileHash -Algorithm SHA256`).
The self-signed public certificate is `chatz-signing-public.cer` (present only
when the build used the ephemeral certificate).

Builds without the release secrets ship unbaked and say so in the app; only
official releases carry the keys.

## Build from source

### Requirements

All platforms:
- Rust 1.100.1 (pinned by `rust-toolchain.toml`; `rustup` installs it), Go 1.26+
- Bend 2 on `PATH` or at `~/.bend/bin/bend`: `curl -fsSL https://bend-lang.com/install.sh | sh`

Windows only:
- WSL, with Bend 2 installed inside WSL (the gate runs the proof through WSL)
- MSYS2 binutils: `pacman -S mingw-w64-ucrt-x86_64-binutils`, with `C:\msys64\ucrt64\bin` on PATH.

Linux/macOS:
- No WSL or MSYS2; Bend and the build run natively. On Linux also install a C toolchain and the usual `wgpu` windowing libraries (X11/Wayland).

### Run

```powershell
cargo run -p app-ui
```

`app-ui/build.rs` runs `go build` and embeds the sidecar, so a missing Go
toolchain fails the build with a clear message.

### Telegram credentials

End users only enter a phone number: release builds bake the developer's
`api_id` / `api_hash` into the binary, so nothing is asked of them. The values
are never committed; they come from the build environment:

```powershell
$env:CHATZ_TG_API_ID   = "<id from https://my.telegram.org>"
$env:CHATZ_TG_API_HASH = "<hash from https://my.telegram.org>"
cargo build --release -p app-ui
```

Resolution order in debug builds is runtime env `TG_API_ID`/`TG_API_HASH`, then
`%APPDATA%\ChatMux\telegram.json`, then the baked pair; a release build ignores
the first two and uses only the baked pair. A build without baked values still
works for developers, and its Telegram panel says the build has no app
credentials. See [provider-telegram](crates/provider-telegram/README.md).

> **Known limitation:** archived Telegram chats are not synced yet. `grammers`
> 0.12 `iter_dialogs` pages the main folder only; the archive (folder 1) needs a
> separate raw `messages.getDialogs` pass.

### Release secrets

`.github/workflows/release.yml` bakes these from GitHub Actions **environment**
secrets of the `release` environment (never echoed, never committed). The
environment allows deployments only from tags matching `v*`, and it requires
the repo owner's approval, so a release waits for that approval before the
secrets are exposed. Branches, forks and PRs never receive them: their builds
are unbaked and say so loudly in the log. Only official releases carry all of
them:

| Secret | Purpose |
|---|---|
| `CHATZ_TG_API_ID` | Telegram app id (from https://my.telegram.org) |
| `CHATZ_TG_API_HASH` | Telegram app hash |
| `CHATZ_SLACK_CLIENT_ID` | Slack OAuth app client id (T-17) |
| `CHATZ_SLACK_CLIENT_SECRET` | Slack OAuth app client secret (T-17) |
| `CHATZ_SLACK_APP_TOKEN` | Slack Socket Mode app-level token (T-17) |
| `WINDOWS_CERT_PFX_BASE64` | Base64 of the real Windows code-signing `.pfx` |
| `WINDOWS_CERT_PASSWORD` | Password for that `.pfx` |

Set them as environment secrets, not repository secrets:

```bash
gh secret set CHATZ_TG_API_ID --env release
```

(the rest likewise). Two rules keep this safe:

- Never add a repository-level copy. Only the tag-only `release-build` job may
  name a secret, and it runs with `environment: release`.
- Releases are cut only by pushing a `v*` tag. `workflow_dispatch` and PR runs
  are unbaked dry runs: they produce no Release, and baked binaries are never
  uploaded as workflow artifacts.

Without the two `WINDOWS_CERT_*` secrets the Windows build is still signed, but
with a per-release ephemeral self-signed certificate (public `.cer` attached).

## Slack sign-in

Slack is one button: **Sign in with Slack**. The app opens the system browser,
finishes OAuth v2 on a one-shot `127.0.0.1` loopback redirect, verifies a random
`state`, and stores the resulting tokens encrypted with the same
`session-crypto` scheme as the Telegram session (own magic and keyring entry).
End users do not create a Slack app and do not set env vars.

The developer's Slack app identity (client id/secret and the Socket Mode
app-level token) is baked into release builds from
`CHATZ_SLACK_CLIENT_ID` / `CHATZ_SLACK_CLIENT_SECRET` /
`CHATZ_SLACK_APP_TOKEN`, exactly like the Telegram credentials. The one-time
app creation, redirect URL, scopes and secrets are documented in
[provider-slack](crates/provider-slack/README.md). Runtime env
(`SLACK_CLIENT_ID`, …) and `slack.json` are debug-only developer overrides; a
release ignores them. The stored OAuth token is the only runtime token in a
release build.

## Instagram DM / Messenger

Instagram DMs and Facebook Messenger run through the same Go sidecar binary as
WhatsApp (`sidecar-go`), using [`messagix`](https://go.mau.fi/mautrix-meta).
Messenger is its own platform slot and its own OS process: an Instagram crash
cannot touch WhatsApp, Telegram or Messenger (laws
`ig_crash_leaves_whatsapp` / `messenger_crash_leaves_instagram` / L5).

### Sign-in

Each Meta panel offers two honest paths:

1. **Username + password + 2FA (primary).** Instagram uses
   `instameow.CreateInstagramWebSession`; Messenger uses the MessengerLite
   login. If Meta asks for a challenge, the panel takes a TOTP, SMS,
   WhatsApp or email code, or tells you to approve the sign-in in the official
   app on another device and polls until it completes. A wrong password or code
   becomes `Failed(bad_credentials)` and is **never retried automatically**. A
   429 becomes `Failed(rate_limited)` with a cooldown; wait and press Sign in
   again. A captcha, passkey or unsupported checkpoint becomes
   `Failed(unsupported)` and the panel offers the cookie fallback. Each login
   attempt has a 3-minute deadline; an approve-on-another-device poll that
   times out becomes `Failed(timeout)`.
2. **Guided cookie import (fallback).** Paste a whole `Cookie` header, a
   Netscape `cookies.txt`, a JSON export, or a `Copy as cURL` command. The four
   formats are parsed and normalized; required cookies are checked before
   anything is sent. Instagram needs `sessionid`, `csrftoken`, `ds_user_id`;
   Messenger needs `xs`, `c_user`, `datr`. The app never reads browser profile
   files.

The password is used once, zeroized in Rust (`zeroize`) and never stored. The
resulting cookie set is:
- emitted by the sidecar only after a confirmed login, then stored **encrypted
  at rest** with the same scheme as the Telegram session (DPAPI on Windows, OS
  keychain + XChaCha20-Poly1305 on Linux/macOS), in
  `%LOCALAPPDATA%\ChatMux\instagram.cookies` or `messenger.cookies`;
- redacted from `Debug` output and never logged by the Rust or Go side;
- never committed; `*.cookies` is gitignored.

### Account safety

A password login from this app looks like a new device to Meta. That is
expected: enable two-factor authentication first, keep the official app signed
in so you can approve a login request, and use a dedicated account. Meta can
still require a captcha, passkey or checkpoint this client cannot complete;
that is why the cookie fallback exists. Reusing cookies avoids a new-device
checkpoint but copies a full-account credential, so treat the paste as a secret.

There is no real network in the gate: the Go sidecar has a deterministic fake
login backend selected by `CHATMUX_TEST_FAKE_LOGIN=1`. `meta_login_smoke`
proves password success, TOTP success and failure without retry, unsupported
checkpoint -> cookie fallback, 429 cooldown, all four cookie formats, the
70 KiB import cap, a superseded login never overwriting cookies or connecting,
an approve poll timing out, double-submit rejection, encrypted persistence, the
password never appearing in files or logs, and Messenger crash isolation.
`instagram_smoke` keeps proving the T-14 cookie path.

> **ToS risk.** `messagix` is an unofficial Meta client. Using it with your own
> account is not endorsed by Meta and can violate the Instagram/Messenger Terms
> of Service. Accounts have been flagged, rate-limited or banned for automated
> or third-party clients, and the protocol can break without notice. Use a
> dedicated account and accept that risk; this is the same reason personal
> Discord user-token clients are out of scope in the BLUEPRINT.

## Settings and first run

A first launch with nothing signed in opens a Welcome screen listing all five
services, each with one sign-in action: Telegram (phone), WhatsApp (QR), Slack
(browser OAuth), Instagram and Messenger (password/2FA with cookie fallback).
The same actions live on the Settings screen, which also has:

- appearance: Auto/Light/Dark theme, six accent colours, text size presets
  (90%, 100%, 115%, 130%), and **Reduce motion**;
- per-platform accounts: signed-in state, **Sign in** / **Sign out** (deletes
  that platform's encrypted session or cookie file) and **Remove data** (asks
  once, then deletes that platform's cached rooms and messages, clears its FTS
  rows in one SQLite transaction, and signs it out; other platforms are
  untouched);
- notifications on/off and message previews on/off (previews off shows the
  sender only);
- media and storage: cache limit (128 MB to 4 GB, default 1 GB), **Clear media
  cache**, and auto-download switches for images, videos and files/voice notes
  with a per-platform Default/On/Off override;
- **Start minimized to tray**;
- local data folders, read-only, each with an **Open** button: app data
  (`%APPDATA%\ChatMux`: settings, `chatmux.sqlite`, media cache, Telegram
  session, native WhatsApp `wa-native.sqlite`), sidecar data
  (`%LOCALAPPDATA%\ChatMux`: Instagram and Messenger cookies, WhatsApp sidecar
  fallback data) and logs (`%LOCALAPPDATA%\ChatMux\logs`);
- the version and **laws proven: 477**.

Settings are a small `settings.json` written atomically under
`%APPDATA%\ChatMux`. It holds only UI preferences (booleans, theme, accent,
text zoom, and the WhatsApp backend); account secrets stay in the providers'
encrypted files. A corrupt file is moved to `settings.json.bad` before defaults
are used. The first-run Welcome is shown once; **Skip for now** or the first
successful sign-in records `welcome_done`, so later launches go straight to the
app.

End users never set an environment variable or edit a config file. Build-time
`CHATZ_*` values are baked into release binaries. Runtime overrides
(`TG_API_*`, `telegram.json`, `SLACK_CLIENT_*`, `slack.json`,
`CHATMUX_SLACK_TOKEN` / `SLACK_*_TOKEN`) are compiled only in debug builds:
a release build ignores all of them and uses only its baked identity and the
signed-in OAuth token, so a stray env var cannot replace the user's account and
sign-out sticks. `cargo xtask check` renders the Welcome and Settings screens
headlessly (`ui_smoke`) and writes PNGs under `target/screens`.

## Check

```bash
cargo xtask check
```

This proves the laws, runs clippy, `go vet` and the build, then every `crates/*/examples/*_smoke.rs`. It must print `GATE PASSED`. A missing tool fails the gate. CI (`.github/workflows/check.yml`) runs it on every PR: `gate-linux` runs the full gate (Bend native) as the required check, and `build-windows` runs `cargo xtask check --no-proofs` because hosted Windows runners have no WSL for Bend.

`--no-proofs` is CI-only for that Windows job. The `CI`/`GITHUB_ACTIONS` guard is advisory, it prints `GATE PASSED (NO PROOFS)` rather than `GATE PASSED`, it never counts as done, and `gate-linux` (full proofs) is the required check.

## Layout

```
spec/        LAWS.bend (types + 477 laws), PROOF.bend (proofs)
crates/
  chat-core/          state, events, SQLite store, settings, media, notifications (examples/*_smoke.rs)
  session-crypto/     shared at-rest encryption (DPAPI / keychain + XChaCha20-Poly1305)
  provider-telegram/  native Telegram provider (examples/*_smoke.rs)
  provider-whatsapp/  native WhatsApp provider over whatsapp-rust (examples/*.rs)
  provider-sidecar/   Go sidecar supervisor, embedded binary, Meta cookies (examples/*_smoke.rs)
  provider-slack/     native Slack provider, OAuth relay (examples/*.rs)
  app-ui/             the app and Settings screen (rune UI) (examples/*.rs)
  xtask/              cargo xtask check (cross-platform gate)
sidecar-go/  Go sidecar: Instagram/Messenger (messagix) + WhatsApp (whatsmeow) fallback
```
