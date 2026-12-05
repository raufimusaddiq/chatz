# AGENTS.md

Read BLUEPRINT.md first. It is the spec.

## Workflow (for every change)

1. If the change adds or changes a state rule, write the law in `spec/LAWS.bend` and its proof in `spec/PROOF.bend` first.
2. Prove it. Bend runs through WSL on Windows and natively on Linux/macOS; `cargo xtask check` picks the right one. The proof must print `ALL PROOFS CHECK`.
3. Enforce the law in Rust through types: private fields, typestate, `BTreeMap`, owned IDs.
4. Run `cargo xtask check`. It must print `GATE PASSED` before you commit.

## Rules

- No unit tests: no `#[test]`, no `proptest`, no `tests/`. Runtime checks go in `crates/*/examples/*_smoke.rs`; `cargo xtask check` discovers and runs every one.
- No `unwrap`, `expect`, `panic!` or slice indexing. The lints deny them.
- No `unsafe`, except in `crates/provider-sidecar/src/win32_job.rs` and `crates/provider-sidecar/src/linux_job.rs`, where each block needs a `// SAFETY:` comment.
- `AppState` changes only through `AppState::reduce`. The UI only borrows it. No `Arc<Mutex<AppState>>`, no `RefCell`.
- Channels must be bounded (`mpsc::channel(256)`). Never use `unbounded_channel`.
- Never commit secrets or session files (API keys, tokens, `*.session`).
- Don't edit BLUEPRINT.md outside an explicit ticket that allows it.
- `cargo xtask check --no-proofs` is CI-only (the Windows job, which has no WSL/Bend). Its env guard is advisory, it never counts as done, and `gate-linux` (full proofs) is the required check.

## Done means

A ticket is not done until its report includes one of these:

- **Laws → Rust map:** each new or changed law in `spec/LAWS.bend`, its proof in `spec/PROOF.bend`, and the exact Rust function that mirrors it 1-to-1, or
- **"No state rule changed"**, with a one-line reason (e.g. docs or tooling only).

A rule counts as a state rule if it decides what state is allowed next or what a failure does: status, auth, unread, ordering, isolation, retries, file or session safety, config precedence, and so on. If one was added without a law, reviewers must send the ticket back.

## Law tags

Every `law <name>` in `spec/LAWS.bend` is tagged on the one Rust function that mirrors it, as a doc-comment line directly above that function:

```rust
/// LAW: status_delivered_to_read
pub fn transition_status(..) -> .. { .. }
```

- One tag per law, exactly the law's name. A tag for a law that does not exist fails the gate, and so does a law with no tag.
- The tagged function must be called from production src (`crates/*/src`, not `examples/`), outside its own body. Calls in comments and strings do not count. A free fn is called by name or path, a method after `.` or `::`; a same-named method cannot satisfy a free-fn law.
- A law with no such mirror fn gets the missing pure fn written first, and the real code routed through it.
- `cargo xtask check` parses `spec/LAWS.bend`, `spec/PROOF.bend` and every `crates/**/*.rs`, and fails closed naming the file, line and law.
- Known limit: the gate scans source text. A call that only exists in dead code or behind `#[cfg]` the compiler removes is not evaluated; that is left to the compiler and review.

## Git

- `main` is protected. Every change lands through a PR, squash-merged.
- Commit with a clean tree, and keep each commit to one ticket.
