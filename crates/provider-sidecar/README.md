# provider-sidecar

WhatsApp provider over the Go `wa-sidecar` process (BLUEPRINT sections 7D, 8B, 8C).

## Distribution

The Go binary is **not embedded** with `include_bytes!`. `SidecarConfig::resolve`
looks for it in this order:

1. `CHATMUX_SIDECAR` environment variable.
2. Next to the running `app-ui` executable (`wa-sidecar.exe` on Windows, `wa-sidecar` elsewhere).
3. `sidecar-go/wa-sidecar(.exe)` in the working directory (development).
4. `target/debug/wa-sidecar(.exe)`.

Build it with:

```
cd sidecar-go && go build -o ../target/debug/wa-sidecar.exe .
```

The WhatsApp session database lives under the OS data directory from the
`directories` crate (`data_local_dir()/ChatMux/whatsapp.db`), never in the
repository.

## Lifecycle

* Lazy spawn: the caller starts the provider only when WhatsApp is activated.
* Windows: `CREATE_NO_WINDOW` + a private RAII Job Object with
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (`src/win32_job.rs`).
* Linux: `PR_SET_PDEATHSIG(SIGKILL)` + its own process group (`src/linux_job.rs`).
* All OSes: the Go process exits on stdin EOF.
* Crash: emit `SidecarCrashed { platform: WhatsApp }`, then restart with the
  capped exponential backoff from `spec/LAWS.bend`.
