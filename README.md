# chatz

A native desktop chat app that puts Telegram, WhatsApp, Slack and Instagram DMs in one window. It is built for Windows first, and also runs on Linux and macOS. It is written in Rust. There is no WebView, Electron or server; the app talks to each platform directly from your PC.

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

All platforms:
- Rust (stable), Go 1.23+
- Bend 2 on `PATH` or at `~/.bend/bin/bend`: `curl -fsSL https://bend-lang.com/install.sh | sh`

Windows only:
- WSL, with Bend 2 installed inside WSL (the gate runs the proof through WSL)
- MSYS2 binutils: `pacman -S mingw-w64-ucrt-x86_64-binutils`, with `C:\msys64\ucrt64\bin` on PATH.

Linux/macOS:
- No WSL or MSYS2; Bend and the build run natively. On Linux also install a C toolchain and the usual `wgpu` windowing libraries (X11/Wayland).

## Run

```powershell
cargo run -p app-ui
```

## Check

```bash
cargo xtask check
```

This proves the laws, runs clippy, `go vet` and the build, then every `crates/*/examples/*_smoke.rs`. It must print `GATE PASSED`. A missing tool fails the gate.

## Layout

```
spec/        LAWS.bend, PROOF.bend
crates/
  chat-core/          state, events, SQLite store
  app-ui/             the app (rune UI)
  provider-telegram/  Telegram
  provider-sidecar/   runs the Go sidecar
  xtask/              cargo xtask check (cross-platform gate)
sidecar-go/  WhatsApp bridge (Go)
```
