# chatz

[![check](https://github.com/raufimusaddiq/chatz/actions/workflows/check.yml/badge.svg?branch=main)](https://github.com/raufimusaddiq/chatz/actions/workflows/check.yml)

A native desktop chat app that puts Telegram, WhatsApp, Slack and Instagram DMs in one window. It is built for Windows first, and also runs on Linux and macOS. It is written in Rust. There is no WebView, Electron or server; the app talks to each platform directly from your PC.

The full design is in [BLUEPRINT.md](BLUEPRINT.md).

## Status

| Phase | What | State |
|---|---|---|
| 0 | Workspace, laws (Bend), `chat-core`, check gate | done |
| 1 | UI skeleton (rune), mock data | done |
| 2 | Telegram (auth, encrypted session [T-8], baked credentials [T-9]) | in progress |
| 3 | WhatsApp Go sidecar, supervision, QR UI (T-4) | done |
| 4 | Search, notifications, tray, Slack (one-click OAuth sign-in, T-17); Instagram DM via the same Go sidecar (T-14) | done |

## Install

Download the file for your OS from the
[latest release](https://github.com/rafimusaddiq/chatz/releases/latest) and run
it. You do not need Rust, Go, a separate sidecar, or any environment variables:
the WhatsApp/Instagram sidecar is embedded in the app, and the developer's
Telegram and Slack app keys are baked in at build time.

- **Windows x64:** `ChatMux-<version>-x64.exe` (Inno Setup installer) or the
  portable `chatz-windows-x64.exe`. The app, the embedded sidecar and the
  installer are Authenticode-signed. With the
  `WINDOWS_CERT_*` repository secrets the signature uses the official
  code-signing certificate; without them each build is signed by a fresh
  self-signed certificate, so SmartScreen shows *Unknown publisher* unless you
  import `chatz-signing-public.cer` from the release. Never ignore a signature
  warning.
- **Linux x64:** `chatz-linux-x64.tar.gz`. Extract it and run `./chatz/chatz`;
  `chatz.desktop` is included. The usual `wgpu` windowing libraries are needed.
- **macOS:** `chatz-macos-arm64-<version>.dmg` or `chatz-macos-x64-<version>.dmg`.
  Unsigned for now: right-click *ChatMux.app* -> *Open* the first time.

Every release also ships `SHA256SUMS.txt`; verify a download with
`sha256sum -c SHA256SUMS.txt` (Windows: compare `Get-FileHash -Algorithm SHA256`).
The self-signed public certificate is `chatz-signing-public.cer` (present only
when the build used the ephemeral certificate).

Builds without the repository secrets ship unbaked and say so in the app; only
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

Resolution order is runtime env `TG_API_ID`/`TG_API_HASH`, then
`%APPDATA%\ChatMux\telegram.json`, then the baked pair; the first two are
developer overrides. A build without baked values still works for developers,
and its Telegram panel says the build has no app credentials. See
[provider-telegram](crates/provider-telegram/README.md).

### Release secrets

`.github/workflows/release.yml` bakes these from GitHub Actions secrets (never
echoed, never committed). A build with any of them missing still works and says
so loudly in the log; only official releases carry all of them:

| Secret | Purpose |
|---|---|
| `CHATZ_TG_API_ID` | Telegram app id (from https://my.telegram.org) |
| `CHATZ_TG_API_HASH` | Telegram app hash |
| `CHATZ_SLACK_CLIENT_ID` | Slack OAuth app client id (T-17) |
| `CHATZ_SLACK_CLIENT_SECRET` | Slack OAuth app client secret (T-17) |
| `CHATZ_SLACK_APP_TOKEN` | Slack Socket Mode app-level token (T-17) |
| `WINDOWS_CERT_PFX_BASE64` | Base64 of the real Windows code-signing `.pfx` |
| `WINDOWS_CERT_PASSWORD` | Password for that `.pfx` |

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
(`SLACK_CLIENT_ID`, …) and `slack.json` are developer overrides only.

## Instagram DM / Messenger

Instagram DMs run through the same Go sidecar binary as WhatsApp
(`sidecar-go`), using [`messagix`](https://go.mau.fi/mautrix-meta). The `start`
command's `platform` field selects the backend, and the app spawns **one sidecar
process per platform**, so an Instagram crash never touches WhatsApp or
Telegram (law `ig_crash_leaves_whatsapp` / L5).

Sign-in is a pasted browser session cookie set (`sessionid`, `csrftoken`,
`ds_user_id`). The cookie string is:
- stored **encrypted at rest** with the same scheme as the Telegram session
  (DPAPI on Windows, OS keychain + XChaCha20-Poly1305 on Linux/macOS), in
  `%LOCALAPPDATA%\ChatMux\instagram.cookies`;
- redacted from `Debug` output and never logged by the Rust or Go side;
- never committed; `*.cookies` is gitignored.

There is no real login in the gate: `instagram_smoke` starts the sidecar with
`CHATMUX_TEST_NO_NETWORK=1` and fake/no cookies, then proves
`WaitingForCookies` -> `Error`, the L4 send block, encryption at rest, crash
isolation and terminal Stop.

> **ToS risk.** `messagix` is an unofficial Meta client. Using it with your own
> account is not endorsed by Meta and can violate the Instagram/Messenger Terms
> of Service. Accounts have been flagged, rate-limited or banned for automated
> or third-party clients, and the protocol can break without notice. Use a
> dedicated account and accept that risk; this is the same reason personal
> Discord user-token clients are out of scope in the BLUEPRINT.

## Check

```bash
cargo xtask check
```

This proves the laws, runs clippy, `go vet` and the build, then every `crates/*/examples/*_smoke.rs`. It must print `GATE PASSED`. A missing tool fails the gate. CI (`.github/workflows/check.yml`) runs it on every PR: `gate-linux` runs the full gate (Bend native) as the required check, and `build-windows` runs `cargo xtask check --no-proofs` because hosted Windows runners have no WSL for Bend.

`--no-proofs` is CI-only for that Windows job. The `CI`/`GITHUB_ACTIONS` guard is advisory, it prints `GATE PASSED (NO PROOFS)` rather than `GATE PASSED`, it never counts as done, and `gate-linux` (full proofs) is the required check.

## Layout

```
spec/        LAWS.bend (types + laws), PROOF.bend (proofs)
crates/
  chat-core/          state, events, SQLite store (examples/store_smoke.rs)
  app-ui/             the app (rune UI)
  provider-telegram/  Telegram + encrypted session (examples/*_smoke.rs)
  provider-sidecar/   runs the Go sidecar (examples/sidecar_smoke.rs)
  xtask/              cargo xtask check (cross-platform gate)
sidecar-go/  WhatsApp + Instagram bridge (Go)
```
