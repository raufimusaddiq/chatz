# provider-sidecar

Supervisor for the Go `wa-sidecar` process, which serves **WhatsApp** and
**Instagram DM / Messenger** (BLUEPRINT sections 7D, 8B, 8C). One process per
platform, selected by the `start` command's `platform` field: a crash on one
never touches the other (L5).

## Distribution (T-16)

Release builds embed the Go binary in `app-ui` (`build.rs` runs `go build` and
`src/lib.rs` uses `include_bytes!`). `SidecarConfig::resolve_embedded` extracts
it to `data_local_dir()/ChatMux/bin` on first use. Before every spawn its sha256
is checked against the embedded image; a missing or tampered file is rewritten
with an atomic tmp+rename, so a tampered binary is never executed (law
`sidecar_spawn_runs_only_matching`).

Debug builds prefer a developer-built sidecar from `find_binary`:

1. `CHATMUX_SIDECAR` environment variable.
2. Next to the running `app-ui` executable (`wa-sidecar.exe` on Windows, `wa-sidecar` elsewhere).
3. `sidecar-go/wa-sidecar(.exe)` in the working directory (development).
4. `target/debug/wa-sidecar(.exe)`.

`find_binary` is compiled only under `debug_assertions`; a release app has no
filesystem override. Build the Go sidecar with Go 1.26+:

```
cd sidecar-go && go build -o ../target/debug/wa-sidecar.exe .
```

The WhatsApp session database lives under the OS data directory from the
`directories` crate (`data_local_dir()/ChatMux/whatsapp.db`), never in the
repository.

Instagram cookies are written to `data_local_dir()/ChatMux/instagram.cookies`,
encrypted with the shared `session-crypto` crate (the T-8 scheme: DPAPI on
Windows, OS keychain + XChaCha20-Poly1305 elsewhere). The plaintext is only in
memory, `CookieJar`'s `Debug` is redacted, and the file is gitignored.

> **ToS risk.** `messagix` is an unofficial Meta client. Using it with your own
> account is not endorsed by Meta and can violate the Instagram/Messenger Terms
> of Service. Accounts have been flagged, rate-limited or banned for automated
> or third-party clients, and the protocol can break without notice. Use a
> dedicated account and accept that risk; this is the same reason personal
> Discord user-token clients are out of scope in the BLUEPRINT.

## Lifecycle

* Lazy spawn: the caller starts a provider only when its platform is activated.
* One process per platform: `spawn` (WhatsApp) and `spawn_instagram` each get
  their own supervisor, child and Job Object, so crashes are isolated (L5).
* Windows: `CREATE_NO_WINDOW | CREATE_SUSPENDED`, assign to a private RAII Job
  Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, then resume the primary
  thread (`src/win32_job.rs`). A job failure drops the suspended child, which
  kills and reaps it.
* Linux: `PR_SET_PDEATHSIG(SIGKILL)` + its own process group (`src/linux_job.rs`).
* All OSes: the Go process exits on stdin EOF.
* Crash: emit `SidecarCrashed { platform }`, then restart with the
  capped exponential backoff from `spec/LAWS.bend`.
* Restart: replay the remembered `Start { platform, data_dir, cookies }` before
  wiring the new stdin, so the respawned child resumes. WhatsApp reaches
  `WaitingForQr` (fresh session) or `Connected` with `restored_session` (stored
  session); Instagram reaches `WaitingForCookies`, `Error` or `Connected` with
  `cookie_login`.
* Stop is terminal: `Stopped` never respawns; selecting the platform again
  creates a fresh supervisor (`should_attach`).
