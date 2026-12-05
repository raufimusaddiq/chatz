# Blueprint: Unified Native Desktop Chat App (Rust + Rune + Bend 2)

A **native desktop** all-in-one chat application (Windows first, also Linux and macOS) (**zero WebView/Electron**, **zero VPS/Matrix**) built with a **Rust-first** architecture, **Laws-Driven Development (LDD)** using [Bend 2](https://github.com/bendlang/bend), **strict Memory & Borrow-Checker Safety**, and **zero unit tests**—correctness is guaranteed through formal proofs (`bend check`) and compile-time / structural enforcement in Rust's type system.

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
| **Sidecar Language** | **Go** (1.23+) | Exclusively wraps chat protocols whose stable libraries only exist in Go, with minimal RAM overhead (~15–25 MB) and full OS address-space isolation from Rust. |
| **Go Sidecar Provider (MVP)** | **`whatsmeow`** (`go.mau.fi/whatsmeow`) | The most mature and actively maintained WhatsApp multi-device library (QR code login). |
| **Go Sidecar Provider (Expansion)** | **`messagix`** (`mautrix/meta`) | Go module for Instagram DM & FB Messenger in Phase 4, sharing the same sidecar binary. |
| **Rust ↔ Go IPC** | **NDJSON** over `stdin` / `stdout` | Ultra-thin newline-delimited JSON protocol with strict line-size limits (bounded buffer); avoids CGO/FFI `.dll` memory-corruption risks. |
| **OS Integration** | **`windows-sys` / `windows`** crate + Win32 API on Windows; native APIs elsewhere | Silent sidecar spawning (`CREATE_NO_WINDOW`), process lifecycle binding via a **Windows Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) inside an isolated RAII module, with Linux/macOS equivalents (section 8C); native notifications and system tray. |
| **Verification & Build Gate** | **`cargo xtask check`** (`bend`, **`cargo clippy`**, **`go vet`**, **MSYS2 MinGW-w64** on Windows) | Replaces unit tests with formal proof checking + strict static analysis (`-D warnings`, `-D clippy::unwrap_used`, `-D clippy::expect_used`, `-D clippy::panic`, `-D clippy::indexing_slicing`). One cross-platform Rust runner; Bend goes through WSL on Windows and runs natively elsewhere. |

## 3. Architecture Diagram

```text
┌─────────────────────────────────────────────────────────────┐
│  LAYER 0: FORMAL LAWS (spec/LAWS.bend)                      │
│  Mathematical verification via `bend check`:                │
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
│  `fn view(s: &State, cx: &mut Cx) -> El` (zero mut aliasing)│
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
│   ├── LAWS.bend               # Domain type definitions + formal proofs L1–L6
│   └── PROOF.bend              # Proof harness (run by `cargo xtask check`)
├── crates/
│   ├── chat-core/              # #![forbid(unsafe_code)]
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── model.rs        # Platform, MessageStatus (encapsulated), Owned IDs (Arc<str>)
│   │       ├── event.rs        # ProviderEvent, SidecarCommand, AuthState, AuthInput
│   │       ├── provider.rs     # ChatProvider trait, ConnectedToken (typestate), CoreError
│   │       ├── state.rs        # Single-owner AppState, PlatformSlot, BTreeMap, pure reducer
│   │       └── store.rs        # SQLite persistence (PRIMARY KEY constraints + FTS5)
│   ├── provider-telegram/      # #![forbid(unsafe_code)] — Native Rust implementation (grammers)
│   ├── provider-sidecar/       # #![deny(unsafe_code)] — Only win32_job.rs permits unsafe RAII
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── ipc.rs          # Bounded NDJSON reader/writer (anti-OOM)
│   │       └── win32_job.rs    # Sole FFI module: RAII JobObject + Drop
│   ├── app-ui/                 # #![forbid(unsafe_code)] — Main anomalyco/rune binary
│   └── xtask/                  # Cross-platform `cargo xtask check` gate
└── sidecar-go/                 # Thin Go binary for whatsmeow (+ messagix later)
    ├── go.mod
    └── main.go
```

## 6. Six Core Laws (`spec/LAWS.bend`) & Enforcement *By Code*

Because **no unit tests** are used, every law proven in Bend 2 must have a **structural / compile-time counterpart** in Rust so that violating a law is impossible (fails to compile or is prevented by data structure invariants).

| ID | Law | Formal Invariant (`LAWS.bend`) | Enforcement *By Code* in Rust (Zero Unit Tests) |
| :--- | :--- | :--- | :--- |
| **L1** | **Status Monotonicity** | Status only moves forward: `Sending → Sent → Delivered → Read`. Out-of-order late events are ignored. `Failed` is only reachable from `Sending` and is terminal for that send attempt. | The `status` field on `UnifiedMessage` is **private**; the sole mutator is `advance_status(next)`, mirroring the Bend transition function 1-to-1. |
| **L2** | **Idempotent Upsert** | Applying `MessageReceived(m)` repeatedly produces the exact same state as applying it once. | Backed by `BTreeMap<MessageKey, UnifiedMessage>` in memory and `PRIMARY KEY (platform, room_id, id)` with `ON CONFLICT DO UPDATE` in SQLite. |
| **L3** | **Unread Conservation** | Outgoing messages (`is_from_me == true`) never increment `unread_count`. `mark_read` can never produce a negative value. | `unread_count` is a private `u32` (non-negative by type); mutated exclusively via `apply_incoming` (branching on `is_from_me`) and `reset_unread`. |
| **L4** | **Auth Gate Safety** | `send_text` is only valid when `auth_state(platform) == Connected`. | **Typestate / Capability Token:** `send_text` requires `&ConnectedToken<P>`, whose constructor is private inside `AuthState::Connected`. |
| **L5** | **Fault Isolation** | `SidecarCrashed(p)` only transitions `auth_state(p)` to `Disconnected`, never affecting any platform `q != p`. | Auth states live in isolated per-platform slots (`PlatformSlot`); each provider supervisor only holds handles/channels scoped to its own `Platform`. |
| **L6** | **Deterministic Ordering** | Message ordering within a room is always deterministic by `(timestamp, id)` regardless of network arrival order. | Each room stores messages in a `BTreeMap<(i64, MessageId), UnifiedMessage>`, guaranteeing order automatically by data structure invariant. |

### `spec/LAWS.bend` Reference Skeleton

```bend
# Message Status Type
type MsgStatus:
  Sending
  Sent
  Delivered
  Read
  Failed

# Monotonic & total status transition (L1):
# - Read & Failed are terminal states
# - Failed is only reachable from Sending
# - Late out-of-order events (e.g., Delivered after Read) are ignored
def transition_status(curr: MsgStatus, next: MsgStatus) -> MsgStatus:
  match curr:
    case MsgStatus/Read:
      MsgStatus/Read
    case MsgStatus/Failed:
      MsgStatus/Failed
    case MsgStatus/Sending:
      next
    case MsgStatus/Sent:
      match next:
        case MsgStatus/Delivered: MsgStatus/Delivered
        case MsgStatus/Read:      MsgStatus/Read
        case _:                   MsgStatus/Sent
    case MsgStatus/Delivered:
      match next:
        case MsgStatus/Read: MsgStatus/Read
        case _:              MsgStatus/Delivered

# LAW 1a: Read status never regresses to any other status
def law_read_is_terminal(next: MsgStatus) -> Equal(MsgStatus, transition_status(MsgStatus/Read, next), MsgStatus/Read):
  finally

# LAW 1b: Failed status never transitions to Sent/Delivered/Read
def law_failed_is_terminal(next: MsgStatus) -> Equal(MsgStatus, transition_status(MsgStatus/Failed, next), MsgStatus/Failed):
  finally

# LAW 3: Outgoing messages never increment unread_count
def next_unread(curr: Nat, is_from_me: Bool) -> Nat:
  match is_from_me:
    case Bool/True:  curr
    case Bool/False: Nat/Succ(curr)

def law_self_msg_preserves_unread(curr: Nat) -> Equal(Nat, next_unread(curr, Bool/True), curr):
  finally
```

## 7. Memory Safety & Borrow-Checker Guardrails

To ensure Rust's memory safety guarantees are never undermined by `unsafe`, runtime borrow panics, deadlocks, or unbounded allocations, the workspace enforces five pillars:

### A. Strict `unsafe` Policy & Win32 RAII Isolation
* **Zero `unsafe` in Core, Telegram, & UI:** Enable `#![forbid(unsafe_code)]` at the crate root of `crates/chat-core`, `crates/provider-telegram`, and `crates/app-ui`.
* **Single Isolated FFI Module:** The only `unsafe` code permitted in the entire repository is the Win32 API call for **Windows Job Object** in `crates/provider-sidecar/src/win32_job.rs` (`#![deny(unsafe_code)]` at the crate level, with `#[allow(unsafe_code)]` restricted to private wrappers accompanied by mandatory `// SAFETY:` comments).
* **RAII Handle Ownership:** The Win32 `HANDLE` is wrapped in a private newtype `struct JobObject(HANDLE)` implementing `Drop` (`CloseHandle`) without `Copy`/`Clone`, making handle leaks, double closes, and use-after-close impossible.

### B. Borrow-Checker Hygiene (Single-Owner, No Shared Mutable State)
* **No `Arc<Mutex<AppState>>` & No `RefCell`:** `AppState` is exclusively owned (*single-owner*) by the `anomalyco/rune` UI thread. This eliminates cross-thread deadlocks and prevents runtime borrow panics (`BorrowMutError`) from `RefCell`.
* **Message Passing with Owned Values:** Background Tokio threads (`provider-telegram`, `provider-sidecar`) never borrow `AppState`. All communication flows over directional channels (`mpsc`) transferring ownership of `ProviderEvent` and `UiCommand`.
* **Pure Immutable Borrow in Render Path:** Rune's render function `fn view(s: &AppState, cx: &mut Cx) -> El` only receives `&AppState` (shared immutable borrow). State mutation happens through a single entry point: `AppState::reduce(&mut self, event: ProviderEvent)` outside the render pass.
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
*(Only `provider-sidecar`'s `Cargo.toml` overrides `unsafe_code = "deny"` so `win32_job.rs` remains auditable in isolation.)*

### D. Bounded Memory & Backpressure (Anti-OOM)
The borrow checker prevents use-after-free and data races, but not unbounded memory growth (OOM). Therefore:
* **Bounded Channels Only:** Always use `tokio::sync::mpsc::channel(256)`—`unbounded_channel` is strictly prohibited.
* **Bounded NDJSON Reader:** The sidecar `stdout` reader in `provider-sidecar/src/ipc.rs` must cap the maximum bytes per line (e.g., `MAX_IPC_LINE_BYTES = 1 * 1024 * 1024` via `AsyncReadExt::take`) before JSON parsing so malformed sidecar payloads cannot exhaust RAM.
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
  `auth_changed | room_upserted | message_received | message_status_updated | typing`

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
1. **Silent Spawn:** On Windows launch `wa-sidecar.exe` with `creation_flags(0x08000000)` (`CREATE_NO_WINDOW`) so no console window flashes. Linux and macOS spawn it without an attached terminal.
2. **Anti-Zombie Process (per OS):** Windows assigns the sidecar to a **Windows Job Object** (RAII `JobObject`) with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Linux sets `PR_SET_PDEATHSIG` (or a dedicated process group that is killed on parent exit). macOS uses a parent-watch (kqueue `NOTE_EXIT` or a pipe-close watchdog), since it has no `PDEATHSIG` equivalent. If the main app exits or crashes, the OS terminates the sidecar.
3. **Isolated Auto-Restart:** If the sidecar crashes unexpectedly, `provider-sidecar` emits `AuthChanged { Disconnected }` scoped strictly to that platform (L5) and restarts the sidecar with exponential backoff without disrupting the UI or Telegram.
4. **Lazy Spawn & Distribution:** The sidecar is only spawned when the user activates its platform. For single-`.exe` distribution, the Go binary can be embedded via `include_bytes!` and extracted once to `%LOCALAPPDATA%`.

## 9. Laws-Driven Development Workflow (Zero Unit Tests)

Every feature addition or state change must pass these 4 steps:
1. **Prove the Law (`spec/LAWS.bend`):** Add new types and theorems, then run `bend check spec/LAWS.bend`. Do not write Rust code until the proof passes.
2. **Enforce in Rust's Type System & Borrow Checker (`crates/chat-core`):** Translate the law into by-code constraints (private fields, typestate, exhaustive `match`, `BTreeMap`, owned IDs, SQLite constraints) with zero `unsafe` and zero `unwrap`/`indexing`.
3. **Run the Verification Gate (`cargo xtask check`):**
   ```bash
   cargo xtask check
   ```
   It runs, in order and failing on the first error: the Bend proof, `cargo clippy` with the zero-panic lints, `go vet ./...` in `sidecar-go`, `cargo build --workspace`, and every `crates/*/examples/*_smoke.rs`.
4. **Integrate with UI (`anomalyco/rune`):** Render `&AppState` purely (`fn view(s: &State, cx: &mut Cx) -> El`) and use `anomalyco/rune`'s **headless** mode to verify UI layout and rendering.

## 10. Environment Prerequisites

**All platforms**
* **Rust Toolchain:** Stable, edition 2024.
* **Bend 2 CLI:** `bend` on `PATH` or at `~/.bend/bin/bend`.
* **Go Toolchain (1.23+):** Required for `go vet` and to build the sidecar.
* **Pin `anomalyco/rune` Commit:** Pin the `rune` dependency in `Cargo.toml` to a specific `rev` commit to avoid daily breaking changes.

**Windows only**
* **WSL:** Bend does not run natively on Windows, so the gate runs it through WSL. Install Bend 2 under `~/.bend/bin/bend` inside WSL.
* **MSYS2 / MinGW-w64:** Install `mingw-w64-ucrt-x86_64-binutils` and add `C:\msys64\ucrt64\bin` to `PATH` (required to build `anomalyco/rune` with the GNU toolchain). The gate prepends that directory when it exists.

**Linux / macOS**
* No WSL or MSYS2; Bend and the build run natively.
* **Linux:** A C toolchain and the usual `wgpu` windowing libraries (X11/Wayland) to run the app.

## 11. Implementation Roadmap

* **Phase 0 — Foundation, Formal Guardrails & Memory Safety:** Set up the Cargo workspace with strict `[workspace.lints]` (`unsafe_code = "forbid"`, zero-panic lints), complete `spec/LAWS.bend` (L1–L6), build `crates/chat-core` with typestate and `RoomId`/`MessageId` owned newtypes, and create the `crates/xtask` gate (`cargo xtask check`).
* **Phase 1 — UI Skeleton (`anomalyco/rune`):** Verify Windows build (MinGW), build a 3-column layout (platform sidebar, room list with `El::virtual_rows`, chat area + `TextEdit` + Mica/Acrylic) backed by single-owner `AppState` and a mock provider.
* **Phase 2 — First Native Provider (Telegram):** Implement `provider-telegram` (`#![forbid(unsafe_code)]`) using `grammers` (phone/OTP/2FA auth flow + real-time sync via bounded channel to SQLite).
* **Phase 3 — First Go Sidecar (WhatsApp):** Implement `sidecar-go` (`whatsmeow` + NDJSON) and `provider-sidecar` (`CREATE_NO_WINDOW` + RAII `win32_job.rs` + bounded NDJSON reader + QR login rendering in Rune UI).
* **Phase 4 — Expansion & Polish:** Add global search (SQLite FTS5), native Windows notifications + system tray, and plug in additional providers (Slack in Rust or Instagram DM in the Go sidecar) without modifying UI code.