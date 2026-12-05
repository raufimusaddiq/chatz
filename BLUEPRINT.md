# Blueprint: Unified Native Desktop Chat App (Rust + Rune + Bend 2)

A **native desktop** all-in-one chat application (Windows first, also Linux and macOS) (**zero WebView/Electron**, **zero VPS/Matrix**) built with a **Rust-first** architecture, **Laws-Driven Development (LDD)** using [Bend 2](https://github.com/bendlang/bend), **strict Memory & Borrow-Checker Safety**, and **zero unit tests**—correctness is guaranteed through formal proofs (`cargo xtask check` runs `bend spec/PROOF.bend`) and compile-time / structural enforcement in Rust's type system.

## 1. Core Requirements Checklist

* **Native GPU UI (Windows first, also Linux and macOS):** Powered by `anomalyco/rune` (`wgpu`; D3D12 on Windows, Vulkan/Metal elsewhere), Windows 11 Mica/Acrylic (`El::system_material`, falling back to a plain fill on other OSes), `El::virtual_rows`, native IME `TextEdit`. No WebView or Electron.
* **100% Local (No Matrix / VPS):** Direct connections from your PC to each chat platform. No intermediary servers required.
* **Rust-First, Sidecar Only When Needed:** Use native Rust libraries for platforms with mature ecosystems (`grammers` for Telegram, optionally `slack-morphism` for Slack). Use a thin **Go sidecar** *only* for protocols without a mature Rust equivalent (`whatsmeow` for WhatsApp, optionally `messagix` for IG/FB DM).
* **Single-App Experience:** The Go sidecar is spawned automatically and silently by the Rust binary (no console window on Windows), tied to OS process-lifecycle guarantees per OS (section 8C), and only started when its corresponding account is active (*lazy spawn*).
* **Laws-Driven Development (Bend 2):** All core state-machine laws are formally proven in `spec/LAWS.bend`.
* **Memory & Borrow-Checker Safety:** `#![forbid(unsafe_code)]` across all core & UI crates, strict isolation of Win32 FFI inside an RAII wrapper, single-owner state with zero shared mutable state across threads, bounded memory for IPC/RAM, and zero-panic compiler lints.
* **Zero Unit Tests:** No `#[test]`, `proptest`, or `cargo test`. Every law in `LAWS.bend` is enforced directly by code (*make illegal states unrepresentable* via typestate, private fields, and deterministic data structures).

## 2. Tech Stack

| Layer / Category | Technology / Library | Role & Rationale |
| :--- | :--- | :--- |
| **Formal Verification (LDD)** | **Bend 2** (`bendlang/bend`) | Defines and mathematically proves core state-machine laws (`spec/LAWS.bend`) prior to Rust implementation. |
| **Primary Language (Core & UI)** | **Rust** (Edition 2024) | Native performance, minimal RAM footprint, memory/borrow safety guarantees, and a strong type system to enforce L1–L6 at compile time. |
| **Native GPU UI Framework** | **`anomalyco/rune`** (pinned `rev`) | Direct GPU rendering via `wgpu` (D3D12/DXBC on Windows, Vulkan/Metal on Linux/macOS), Windows 11 Mica/Acrylic (`El::system_material`, plain-fill fallback elsewhere), virtual scrolling (`El::virtual_rows`), `rune::memo`, `rune-edit` (`TextEdit` + native IME), `rune-kit`, Windfoil text rendering, and headless mode for visual verification. |
| **Async Runtime & Core Crates** | **`tokio`**, **`serde`**, **`serde_json`**, **`thiserror`**, **`async-trait`** | Non-blocking networking/IPC on background threads separated from the UI via bounded channels, plus JSON serialization for the sidecar contract. |
| **Local Storage & Search** | **SQLite** (`rusqlite` / `sqlx` + **FTS5**) | Single local source of truth for instant startup, `PRIMARY KEY` constraints (L2), memory paging (anti-OOM), and cross-platform global search. |
| **Native Rust Provider (MVP)** | **`grammers`** (Pure Rust) | Pure Rust + Tokio MTProto implementation for Telegram without heavy C++ dependencies. |
| **Native Rust Provider (Expansion)** | **`slack-morphism`** (Pure Rust) | Native Rust Slack client for work/community messaging in Phase 4. |
| **Sidecar Language** | **Go** (1.26+) | Exclusively wraps chat protocols whose stable libraries only exist in Go, with minimal RAM overhead (~15–25 MB) and full OS address-space isolation from Rust. |
| **Go Sidecar Provider (MVP)** | **`whatsmeow`** (`go.mau.fi/whatsmeow`) | The most mature and actively maintained WhatsApp multi-device library (QR code login). |
| **Go Sidecar Provider (Expansion)** | **`messagix`** (`mautrix/meta`) | Go module for Instagram DM & FB Messenger in Phase 4, sharing the same sidecar binary. |
| **Rust ↔ Go IPC** | **NDJSON** over `stdin` / `stdout` | Ultra-thin newline-delimited JSON protocol with strict line-size limits (bounded buffer); avoids CGO/FFI `.dll` memory-corruption risks. |
| **OS Integration** | **`windows-sys` / `windows`** crate + Win32 API on Windows; native APIs elsewhere | Silent sidecar spawning (`CREATE_NO_WINDOW`), process lifecycle binding via a **Windows Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) inside an isolated RAII module, with Linux/macOS equivalents (section 8C); native notifications and system tray. |
| **Verification & Build Gate** | **`cargo xtask check`** (`bend`, **`cargo clippy`**, **`go vet`**, **MSYS2 MinGW-w64** on Windows) | Replaces unit tests with formal proof checking + strict static analysis (`-D warnings`, `-D clippy::unwrap_used`, `-D clippy::expect_used`, `-D clippy::panic`, `-D clippy::indexing_slicing`). One cross-platform Rust runner; Bend goes through WSL on Windows and runs natively elsewhere. |

## 3. Architecture Diagram

```text
┌─────────────────────────────────────────────────────────────┐
│  LAYER 0: FORMAL LAWS (spec/LAWS.bend)                      │
│  Mathematical verification via `cargo xtask check`:        │
│  status monotonicity, idempotency, unread conservation,     │
│  auth gating, fault isolation, and deterministic ordering.  │
└──────────────────────────┬──────────────────────────────────┘
                           │ (1-to-1 structural mapping)
┌──────────────────────────▼──────────────────────────────────┐
│  LAYER 1: ENFORCED CORE (crates/chat-core)                  │
│  #![forbid(unsafe_code)] · Owned IDs (Arc<str>)             │
│  Typestate guards + BTreeMap + pure `reduce(state, event)`  │
│  + SQLite cache (FTS5 & windowed pagination)                │
└───────────▲─────────────────────────────────▲───────────────┘
            │ Bounded mpsc (owned events)     │ Bounded mpsc (owned events)
┌───────────┴──────────┐            ┌─────────┴───────────────┐
│ LAYER 2A: NATIVE     │            │ LAYER 2B: SIDECAR       │
│ provider-telegram    │            │ provider-sidecar (Rust) │
│ #![forbid(unsafe)]   │            │ (RAII Win32 JobObject)  │
│ (grammers / MTProto) │            │  ↕ Bounded NDJSON IPC   │
└──────────────────────┘            │ wa-sidecar.exe (Go)     │
                                    │ (OS-isolated process)   │
                                    └─────────────────────────┘
                           │ Single-owner AppState (UI thread)
┌──────────────────────────▼──────────────────────────────────┐
│  LAYER 3: NATIVE GPU UI (crates/app-ui - anomalyco/rune)    │
│  #![forbid(unsafe_code)] · Pure borrow `&AppState`          │
│  `fn view(s: &Ui, cx: &mut Cx<Ui>) -> El` (borrows only)    │
└─────────────────────────────────────────────────────────────┘
```

## 4. Platform Breakdown & Scope Boundaries

| Platform | Path | Library | Phase | Notes |
| :--- | :--- | :--- | :--- | :--- |
| **Telegram** | Native Rust | `grammers` | MVP (Phase 2) | Pure Rust + Tokio, officially permits third-party clients (MTProto). |
| **WhatsApp** | Go Sidecar | `whatsmeow` | MVP (Phase 3) | Stable, QR code login, avoids rewriting WhatsApp protocol in Rust. |
| **Slack** | Native Rust | `slack-morphism` | Expansion (Phase 4) | Pure Rust, ideal for work/community chat. |
| **Instagram DM / Messenger** | Go Sidecar | `messagix` (`mautrix/meta`) | Expansion (Phase 4) | Piggybacks on the same Go sidecar binary (session cookie login). |

**Explicitly Out of Scope:**
* **Discord (Personal Account):** Connecting with a user token outside the official client violates Discord's ToS and carries a high risk of account flagging/banning.
* **X (Twitter) & TikTok DM:** Official APIs are closed/prohibitively expensive, and unofficial paths break frequently.

## 5. Workspace Structure

```text
unified-chat/
├── Cargo.toml                  # Workspace root + strict [workspace.lints]
├── .cargo/
│   └── config.toml             # `cargo xtask check` alias
├── BLUEPRINT.md                # This document
├── spec/
│   ├── LAWS.bend               # Types, transition functions, law declarations
│   └── PROOF.bend              # `def Laws.<law>` proofs (run by `cargo xtask check`)
├── crates/
│   ├── chat-core/              # #![forbid(unsafe_code)]
│   │   ├── Cargo.toml
│   │   ├── examples/
│   │   │   └── store_smoke.rs  # SQLite + RAM reducer runtime check
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── auth.rs         # next_auth: phone -> code -> password
│   │       ├── model.rs        # Platform, MessageStatus (encapsulated), Owned IDs (Arc<str>)
│   │       ├── event.rs        # ProviderEvent, SidecarCommand, AuthState, AuthInput
│   │       ├── provider.rs     # ChatProvider trait, ConnectedToken (typestate), CoreError
│   │       ├── state.rs        # Single-owner AppState, PlatformSlot, BTreeMap, pure reducer
│   │       └── store.rs        # SQLite persistence (PRIMARY KEY constraints + FTS5)
│   ├── provider-telegram/      # #![forbid(unsafe_code)] — Native Rust implementation (grammers)
│   │   ├── examples/
│   │   │   ├── auth_flow_smoke.rs
│   │   │   └── session_encryption_smoke.rs
│   │   └── src/
│   │       ├── lib.rs          # Provider loop, credential resolution
│   │       └── session.rs      # Encrypted at-rest session file
│   ├── provider-sidecar/       # #![deny(unsafe_code)] — win32_job.rs + linux_job.rs permit unsafe
│   │   ├── examples/
│   │   │   └── sidecar_smoke.rs
│   │   └── src/
│   │       ├── lib.rs          # Supervisor, restart backoff
│   │       ├── ipc.rs          # Bounded NDJSON reader/writer (anti-OOM)
│   │       ├── linux_job.rs    # PR_SET_PDEATHSIG + process group
│   │       └── win32_job.rs    # RAII JobObject + CREATE_SUSPENDED
│   ├── app-ui/                 # #![forbid(unsafe_code)] — Main anomalyco/rune binary
│   │   └── src/
│   │       └── main.rs
│   └── xtask/                  # Cross-platform `cargo xtask check` gate
│       └── src/
│           └── main.rs
└── sidecar-go/                 # Thin Go binary for whatsmeow (+ messagix later)
    ├── go.mod
    └── main.go
```

## 6. Laws (`spec/LAWS.bend`) & Enforcement *By Code*

Because **no unit tests** are used, every law declared in Bend 2 has a **structural / compile-time counterpart** in Rust so that violating a law is impossible (fails to compile or is prevented by data structure invariants). `spec/PROOF.bend` holds one `def Laws.<law>` per declaration; `cargo xtask check` runs the proof before compiling.

### Real Bend 2 syntax

Types use `type ... is Data:` and `Name{}` constructors. Laws use `law name: for x: T {lhs == rhs : T}`. Proofs are `def Laws.name(...)` returning `{==}` (or cases that end in `{==}`). This is the actual shape in `spec/LAWS.bend` and `spec/PROOF.bend`, not the old `type X:` / `def ... -> Equal(...)` / `finally` skeleton.

```bend
type MsgStatus is Data:
  Sending{}
  Sent{}
  Delivered{}
  Read{}
  Failed{}

def transition_status(curr: MsgStatus, next: MsgStatus) -> MsgStatus:
  match curr:
    case Read{}:
      Read{}
    case Failed{}:
      Failed{}
    case Sending{}:
      next
    case Sent{}:
      match next:
        case Delivered{}:
          Delivered{}
        case Read{}:
          Read{}
        case _:
          Sent{}
    case Delivered{}:
      match next:
        case Read{}:
          Read{}
        case _:
          Delivered{}

law status_read_terminal:
  for next: MsgStatus
  {transition_status(Read{}, next) == Read{} : MsgStatus}
```

```bend
import Base
import ./LAWS.bend as Laws

def Laws.status_read_terminal(next):
  {==}
```

### Law index

Every law is tagged in Rust with `/// LAW: <name>` directly above its mirror function; `cargo xtask check` enforces the tag and the law -> fn -> call-site trace.

Smoke names below resolve to:

- `store_smoke` — `crates/chat-core/examples/store_smoke.rs`
- `auth_flow_smoke` — `crates/provider-telegram/examples/auth_flow_smoke.rs`
- `session_encryption_smoke` — `crates/provider-telegram/examples/session_encryption_smoke.rs`
- `sidecar_smoke` — `crates/provider-sidecar/examples/sidecar_smoke.rs`

#### Status (L1)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `sql_status_guard_matches` | `Store::upsert_message` (`UPSERT_SQL` CASE) | `store_smoke` |
| `status_read_terminal` | `transition_status` / `UnifiedMessage::advance_status` | `store_smoke` |
| `status_failed_terminal` | `transition_status` / `UnifiedMessage::advance_status` | `store_smoke` |
| `status_sending_progresses` | `transition_status` / `UnifiedMessage::advance_status` | `store_smoke` |
| `status_sent_no_regress` | `transition_status` / `UnifiedMessage::advance_status` | `store_smoke` |
| `status_delivered_no_regress` | `transition_status` / `UnifiedMessage::advance_status` | `store_smoke` |
| `status_sent_to_delivered` | `transition_status` / `UnifiedMessage::advance_status` | `store_smoke` |
| `status_delivered_to_read` | `transition_status` / `UnifiedMessage::advance_status` | `store_smoke` |

#### Upsert (L2)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `contains_same` | `RoomState::apply_incoming` via `contains_key` | `store_smoke` |
| `upsert_idempotent_present` | `RoomState::apply_incoming` / `Store::upsert_message` | `store_smoke` |
| `upsert_idempotent_absent` | `RoomState::apply_incoming` / `Store::upsert_message` | `store_smoke` |

#### Unread (L3)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `unread_self_preserved` | `next_unread` via `RoomState::apply_incoming` | `store_smoke` |
| `unread_incoming_increments` | `next_unread` via `RoomState::apply_incoming` | `store_smoke` |
| `unread_reset_is_zero` | `reset_unread` via `RoomState::reset_unread` | `store_smoke` |
| `unread_reset_from_any` | `reset_unread` via `RoomState::reset_unread` | `store_smoke` |

#### Open-room (L3/L5)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `open_room_clears_unread` | `AppState::mark_read` via `AppState::reduce(AppAction::RoomOpened)` | `store_smoke` |
| `open_room_other_platform_untouched` | `AppState::mark_read` (platform-keyed `BTreeMap`) | `store_smoke` |

#### Ordering (L6)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `nat_cmp_refl` | `cmp_nat` via `key_cmp` | `store_smoke` |
| `key_cmp_refl` | `key_cmp` | `store_smoke` |
| `order_singleton` | `insert_message` via `RoomState::apply_incoming` | `store_smoke` |
| `order_timestamp_first` | `key_cmp` | `store_smoke` |
| `order_id_tiebreak` | `key_cmp` | `store_smoke` |
| `order_arrival_independent` | `insert_message` (`BTreeMap` insert) | `store_smoke` |
| `order_arrival_tiebreak` | `insert_message` (`BTreeMap` insert) | `store_smoke` |

#### Auth flow

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `auth_phone_requests_code` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_code_requests_password` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_password_waits` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_input_connected_only_if_connected` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_phone_ignores_code` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_code_ignores_phone` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_password_ignores_code` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_error_retries_phone` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_error_ignores_code` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_connected_terminal` | `auth::next_auth` | `auth_flow_smoke` |
| `auth_disconnected_ignores` | `auth::next_auth` | `auth_flow_smoke` |

#### Auth gate (L4)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `auth_connected_may_send` | `auth::can_send` via `PlatformSlot::is_connected` / `AppState::connected` | `auth_flow_smoke` |
| `auth_disconnected_blocks` | `auth::can_send` via `PlatformSlot::is_connected` / `AppState::connected` | `auth_flow_smoke` |
| `auth_waiting_blocks` | `auth::can_send` via `PlatformSlot::is_connected` / `AppState::connected` | `auth_flow_smoke` |
| `auth_error_blocks` | `auth::can_send` via `PlatformSlot::is_connected` / `AppState::connected` | `auth_flow_smoke` |

#### Isolation (L5)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `isolation_crashed_disconnects` | `AppState::reduce` (`SidecarCrashed` arm) / `PlatformSlot` | `sidecar_smoke` |
| `isolation_other_untouched` | `AppState::reduce` (`SidecarCrashed` arm) / `PlatformSlot` | `sidecar_smoke` |

#### Session file (T-8)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `session_load_fails_keeps_file` | `session::next_session_file` / `session::load_session` | `session_encryption_smoke` |
| `session_plain_migrates` | `session::next_session_file` / `session::load_session` | `session_encryption_smoke` |
| `session_save_encrypts` | `session::next_session_file` / `session::save_session` / `FileSession::persist` | `session_encryption_smoke` |

#### Credentials (T-9)

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `cred_env_wins` | `resolve_source` via `resolve_credentials` | `auth_flow_smoke` |
| `cred_file_beats_baked` | `resolve_source` via `resolve_credentials` | `auth_flow_smoke` |
| `cred_baked_last_resort` | `resolve_source` via `resolve_credentials` | `auth_flow_smoke` |
| `cred_env_half_is_error` | `resolve_source` via `resolve_credentials` | `auth_flow_smoke` |
| `cred_file_half_is_error` | `resolve_source` via `resolve_credentials` | `auth_flow_smoke` |
| `cred_baked_half_is_error` | `resolve_source` via `resolve_credentials` | `auth_flow_smoke` |
| `cred_none_missing` | `resolve_source` via `resolve_credentials` | `auth_flow_smoke` |

#### WhatsApp lifecycle / QR

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `backoff_starts_small` | `Backoff::initial` | `sidecar_smoke` |
| `backoff_250_grows` | `Backoff::bump` | `sidecar_smoke` |
| `backoff_500_grows` | `Backoff::bump` | `sidecar_smoke` |
| `backoff_1000_grows` | `Backoff::bump` | `sidecar_smoke` |
| `backoff_2000_grows` | `Backoff::bump` | `sidecar_smoke` |
| `backoff_4000_grows` | `Backoff::bump` | `sidecar_smoke` |
| `backoff_is_capped` | `Backoff::bump` | `sidecar_smoke` |
| `healthy_run_resets_backoff` | `backoff_after_run` | `sidecar_smoke` |
| `short_run_keeps_backoff` | `backoff_after_run` | `sidecar_smoke` |
| `crash_from_running_enters_backoff` | `phase_transition` | `sidecar_smoke` |
| `crash_after_stop_stays_stopped` | `phase_transition` | `sidecar_smoke` |
| `restart_returns_running` | `phase_transition` | `sidecar_smoke` |
| `stop_from_running_is_terminal` | `phase_transition` | `sidecar_smoke` |
| `stop_from_backoff_is_terminal` | `phase_transition` | `sidecar_smoke` |
| `stopped_cannot_spawn` | `phase_allows_spawn` | `sidecar_smoke` |
| `backoff_may_spawn` | `phase_allows_spawn` | `sidecar_smoke` |
| `attach_after_stop` | `should_attach` / `WhatsAppProvider::should_reattach` | `sidecar_smoke` |
| `no_attach_while_running` | `should_attach` | `sidecar_smoke` |
| `no_attach_while_backoff` | `should_attach` | `sidecar_smoke` |
| `wa_pair_connects` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_restored_connects_from_disconnected` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_restored_connects_from_waiting` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_qr_waits_after_restart` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_qr_never_connects` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_error_blocks_send` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_crash_disconnects` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_crash_blocks_send` | `whatsapp_auth_transition` | `sidecar_smoke` |
| `wa_connected_not_from_qr` | `whatsapp_auth_transition` | `sidecar_smoke` |

#### IPC

| Law | Rust mirror | Smoke |
| :--- | :--- | :--- |
| `ipc_line_at_limit_fits` | `ipc::line_fits` | `sidecar_smoke` |
| `ipc_line_under_limit_fits` | `ipc::line_fits` | `sidecar_smoke` |
| `ipc_line_over_limit_dropped` | `IpcReader::next_event` / `ipc::line_fits` | `sidecar_smoke` |

## 7. Memory Safety & Borrow-Checker Guardrails

To ensure Rust's memory safety guarantees are never undermined by `unsafe`, runtime borrow panics, deadlocks, or unbounded allocations, the workspace enforces five pillars:

### A. Strict `unsafe` Policy
* **Zero `unsafe` in Core, Telegram, & UI:** Enable `#![forbid(unsafe_code)]` at the crate root of `crates/chat-core`, `crates/provider-telegram`, and `crates/app-ui`.
* **Allow-list:** The only `unsafe` code permitted in the repository is in `crates/provider-sidecar/src/win32_job.rs` (Win32 Job Object FFI) and `crates/provider-sidecar/src/linux_job.rs` (`PR_SET_PDEATHSIG`). `provider-sidecar` keeps `#![deny(unsafe_code)]` at the crate level, and each block needs `#[allow(unsafe_code)]` plus a `// SAFETY:` comment.
* **RAII Handle Ownership:** The Win32 `HANDLE` is wrapped in a private newtype `struct JobObject(HANDLE)` implementing `Drop` (`CloseHandle`) without `Copy`/`Clone`, making handle leaks, double closes, and use-after-close impossible.

### B. Borrow-Checker Hygiene (Single-Owner, No Shared Mutable State)
* **No `Arc<Mutex<AppState>>` & No `RefCell`:** `AppState` is exclusively owned (*single-owner*) by the `anomalyco/rune` UI thread. This eliminates cross-thread deadlocks and prevents runtime borrow panics (`BorrowMutError`) from `RefCell`.
* **Message Passing with Owned Values:** Background Tokio threads (`provider-telegram`, `provider-sidecar`) never borrow `AppState`. All communication flows over directional channels (`mpsc`) transferring owned `ProviderEvent`s upward and `UiCommand` / `TelegramCommand` / `SidecarCommand` downward.
* **Pure Immutable Borrow in Render Path:** Rune's render function `fn view(s: &Ui, cx: &mut Cx<Ui>) -> El` receives `&Ui` (a shared borrow of the owner of `AppState`) and only reads it. State mutation happens through a single entry point: `AppState::reduce(&mut self, action: impl Into<AppAction>)` outside the render pass.
* **Owned Keys, Not Reference Graphs:** Avoid self-referential structs or lifetime-annotated references (`&'a UnifiedRoom`) inside `AppState`. Use immutable newtype IDs `RoomId(Arc<str>)` and `MessageId(Arc<str>)` (cheap to `clone`, zero dangling references, borrow-checker friendly).

### C. Zero-Panic & Safe Slicing (`[workspace.lints]`)
Raw indexing (`vec[i]`), `unwrap()`, and `expect()` are forbidden at the compiler level to eliminate out-of-bounds runtime panics:

```toml
# Root Cargo.toml
[workspace.lints.rust]
unsafe_code = "forbid"
missing_debug_implementations = "warn"

[workspace.lints.clippy]
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
indexing_slicing = "deny"
todo = "deny"
unimplemented = "deny"
mem_forget = "deny"
```
*(Only `provider-sidecar`'s `Cargo.toml` overrides `unsafe_code = "deny"` so `crates/provider-sidecar/src/win32_job.rs` and `crates/provider-sidecar/src/linux_job.rs` remain auditable in isolation.)*

### D. Bounded Memory & Backpressure (Anti-OOM)
The borrow checker prevents use-after-free and data races, but not unbounded memory growth (OOM). Therefore:
* **Bounded Channels Only:** Always use `tokio::sync::mpsc::channel(256)`—`unbounded_channel` is strictly prohibited.
* **Bounded NDJSON Reader:** `crates/provider-sidecar/src/ipc.rs` accepts a line only when `line_fits` says it is at most `MAX_IPC_LINE_BYTES` (1 MiB). `IpcReader::next_event` consumes an oversized line in fixed-size chunks, drops it, and counts it in `dropped_lines()` instead of buffering it, so malformed sidecar payloads cannot exhaust RAM.
* **Sliding Window in RAM:** Each room in `AppState` holds only an active window (e.g., up to 200 recent messages in memory). Older messages remain safely in SQLite and are loaded on-demand when scrolling up (`fetch_history`).

### E. Cross-Runtime Memory Isolation (Rust vs Go)
By running Go as a **separate sidecar process** (rather than a CGO/FFI `.dll`), Go's garbage collector and Rust's allocator live in completely separate OS virtual address spaces—eliminating allocator mismatches, C-string memory leaks, and cross-language segfaults.

## 8. `chat-core` Contract & Sidecar IPC Protocol

### A. Domain Types (`crates/chat-core`)
* **`RoomId(Arc<str>)` & `MessageId(Arc<str>)`**: Immutable newtype IDs that prevent argument swaps (`room_id` vs `message_id`) at compile time while keeping clones cheap.
* **`Platform`**: `telegram | whats_app | instagram | slack`
* **`MessageStatus`**: `sending | sent | delivered | read | failed`
* **`MessageContent`**: `text | image | file | unsupported`
* **`AuthState`**: `disconnected | waiting_for_qr | waiting_for_phone | waiting_for_code | waiting_for_password | connected | error`
* **`AuthInput`**: `phone | code | password`
* **`ProviderEvent`** *(flows upward from all providers to Core)*:
  `auth_changed | room_upserted | message_received | message_status_updated | typing | sidecar_crashed`

### B. Sidecar NDJSON Protocol (`stdin` / `stdout`)
The Go sidecar is intentionally kept "dumb" (no local message cache) and communicates via newline-delimited JSON:
* **`stdout` (Go → Rust):** Each line is a single JSON-encoded `ProviderEvent` deserialized directly into the Rust enum (with a strict maximum line-size cap).
* **`stdin` (Rust → Go):** Each line is a single JSON-encoded `SidecarCommand`:
  * `{"cmd": "start", "platform": "whats_app", "data_dir": "..."}`
  * `{"cmd": "send_text", "req_id": "...", "room_id": "...", "text": "...", "reply_to": null}`
  * `{"cmd": "mark_read", "room_id": "...", "message_id": "..."}`
  * `{"cmd": "fetch_history", "req_id": "...", "room_id": "...", "before_id": null, "limit": 50}`
  * `{"cmd": "stop"}`

### C. Sidecar Lifecycle (Single-App Feel, Windows first)
T-4 built this path; the code is `crates/provider-sidecar/src/lib.rs` with `crates/provider-sidecar/src/win32_job.rs` and `crates/provider-sidecar/src/linux_job.rs`.
1. **Silent, suspended spawn:** Windows launches `wa-sidecar.exe` with `CREATE_NO_WINDOW | CREATE_SUSPENDED` so no console flashes and the child cannot run before the Job Object owns it. The child is assigned a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, then `ResumeThread` starts it. If job creation or assignment fails, dropping `SuspendedChild` kills and reaps it, so no orphan escapes. Linux sets its own process group and `PR_SET_PDEATHSIG(SIGKILL)`.
2. **Cross-OS watchdog:** The Go sidecar exits as soon as stdin reaches EOF, so a dead Rust parent cannot leave a live sidecar on any OS. Windows' Job Object and Linux's `PDEATHSIG` are the primary kill paths; stdin-EOF is the safety net.
3. **Isolated restart with capped backoff:** A crash emits `ProviderEvent::SidecarCrashed` and `AuthChanged { Disconnected }` scoped to WhatsApp only (L5); `AppState::reduce` touches just that slot. The supervisor then waits `Backoff` 250 ms, 500 ms, 1 s, 2 s, 4 s, capped at 8 s. A run of at least `HEALTHY_RUN` (60 s) resets the delay; a shorter run keeps it. A remembered `Start` command is replayed to every respawned child, so it resumes from the stored session instead of sitting idle. `Stop` is terminal and leaves the supervisor `Stopped`; selecting WhatsApp again asks for a fresh supervisor.
4. **Lazy spawn & location today:** The sidecar starts only when WhatsApp is activated. It is **not** embedded with `include_bytes!`. `find_binary` looks at `CHATMUX_SIDECAR`, next to the running executable, `sidecar-go/wa-sidecar(.exe)` in the working directory, then `target/debug/wa-sidecar(.exe)`. Session data comes from `directories::ProjectDirs` (`data_local_dir()/ChatMux`), falling back to `.chatmux`.

## 9. Laws-Driven Development Workflow (Zero Unit Tests)

Every feature addition or state change must pass these 4 steps:
1. **Prove the Law (`spec/LAWS.bend` + `spec/PROOF.bend`):** Add the law and its `def Laws.<law>` proof, then run `cargo xtask check` (it runs `bend spec/PROOF.bend`). Do not write Rust code until the proof passes.
2. **Enforce in Rust's Type System & Borrow Checker (`crates/chat-core`):** Translate the law into by-code constraints (private fields, typestate, exhaustive `match`, `BTreeMap`, owned IDs, SQLite constraints) with zero `unsafe` and zero `unwrap`/`indexing`.
3. **Run the Verification Gate (`cargo xtask check`):**
   ```bash
   cargo xtask check
   ```
   It runs, in order and failing on the first error: the Bend proof, `cargo clippy` with the zero-panic lints, `go vet ./...` in `sidecar-go`, `cargo build --workspace`, and every `crates/*/examples/*_smoke.rs`.
4. **Integrate with UI (`anomalyco/rune`):** Render the model purely (`fn view(s: &Ui, cx: &mut Cx<Ui>) -> El`, where `Ui` owns `AppState`) and use `anomalyco/rune`'s **headless** mode to verify UI layout and rendering.

## 10. Environment Prerequisites

**All platforms**
* **Rust Toolchain:** Stable, edition 2024.
* **Bend 2 CLI:** `bend` on `PATH` or at `~/.bend/bin/bend`.
* **Go Toolchain (1.26+):** Required for `go vet` and to build the sidecar.
* **Pin `anomalyco/rune` Commit:** Pin the `rune` dependency in `Cargo.toml` to a specific `rev` commit to avoid daily breaking changes.

**Windows only**
* **WSL:** Bend does not run natively on Windows, so the gate runs it through WSL. Install Bend 2 under `~/.bend/bin/bend` inside WSL.
* **MSYS2 / MinGW-w64:** Install `mingw-w64-ucrt-x86_64-binutils` and add `C:\msys64\ucrt64\bin` to `PATH` (required to build `anomalyco/rune` with the GNU toolchain). The gate prepends that directory when it exists.

**Linux / macOS**
* No WSL or MSYS2; Bend and the build run natively.
* **Linux:** A C toolchain and the usual `wgpu` windowing libraries (X11/Wayland) to run the app.

## 11. Implementation Roadmap

* **Phase 0 — Foundation, Formal Guardrails & Memory Safety: done.** Cargo workspace with strict `[workspace.lints]` (`unsafe_code = "forbid"`, zero-panic lints), `spec/LAWS.bend` types/functions/laws plus `spec/PROOF.bend`, `crates/chat-core` with typestate and `RoomId`/`MessageId` owned newtypes, and the `crates/xtask` gate (`cargo xtask check`).
* **Phase 1 — UI Skeleton (`anomalyco/rune`): done.** Windows build (MinGW), 3-column layout (platform sidebar, room list with `El::virtual_rows`, chat area + `TextEdit` + Mica/Acrylic) backed by single-owner `AppState` and a mock provider.
* **Phase 2 — First Native Provider (Telegram): in progress.** `provider-telegram` (`#![forbid(unsafe_code)]`) over `grammers` with phone/OTP/2FA auth, bounded-channel sync to SQLite, encrypted session files (**T-8**), and baked app credentials (**T-9**).
* **Phase 3 — First Go Sidecar (WhatsApp): done (T-4).** `sidecar-go` (`whatsmeow` + NDJSON) and `provider-sidecar` (`CREATE_NO_WINDOW`, `CREATE_SUSPENDED` + RAII `win32_job.rs`, Linux `PR_SET_PDEATHSIG`, stdin-EOF watchdog, bounded NDJSON reader, Start replay, capped restart backoff), with QR login rendering in the Rune UI.
* **Phase 4 — Expansion & Polish: planned.** Add global search (SQLite FTS5), native Windows notifications + system tray, and plug in additional providers (Slack in Rust or Instagram DM in the Go sidecar) without modifying UI code.