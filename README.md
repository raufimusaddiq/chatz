# chatz

A native Windows chat app that puts Telegram, WhatsApp, Slack and Instagram DMs in one window. It is written in Rust. There is no WebView, Electron or server; the app talks to each platform directly from your PC.

The full design is in [BLUEPRINT.md](BLUEPRINT.md).

## Status

| Phase | What | State |
|---|---|---|
| 0 | Workspace, laws (Bend), `chat-core`, check gate | done |
| 1 | UI skeleton (rune), mock data | done |
| 2 | Telegram | in progress |
| 3 | WhatsApp (Go sidecar) | planned |
| 4 | Search, notifications, tray, Slack | planned |

## Requirements

- Windows 11, Rust (stable), Go 1.23+
- WSL with Bend 2: `curl -fsSL https://bend-lang.com/install.sh | sh`
- MSYS2 binutils: `pacman -S mingw-w64-ucrt-x86_64-binutils`, with `C:\msys64\ucrt64\bin` on PATH

## Run

```powershell
cargo run -p app-ui
```

## Check

```powershell
powershell -ExecutionPolicy Bypass -File spec/check.ps1
```

This proves the laws, runs clippy, `go vet` and the build, and runs a store smoke check. It must print `GATE PASSED`.

## Layout

```
spec/        LAWS.bend, PROOF.bend, check.ps1
crates/
  chat-core/          state, events, SQLite store
  app-ui/             the app (rune UI)
  provider-telegram/  Telegram
  provider-sidecar/   runs the Go sidecar
sidecar-go/  WhatsApp bridge (Go)
```
