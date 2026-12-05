# AGENTS.md

Read BLUEPRINT.md first. It is the spec.

## Workflow (for every change)

1. If the change adds or changes a state rule, write the law in `spec/LAWS.bend` and its proof in `spec/PROOF.bend` first.
2. Prove it. Bend runs only in WSL:
   `wsl -e bash -c "cd /mnt/d/VibeCoding/chatmux && ~/.bend/bin/bend spec/PROOF.bend"` must print `ALL PROOFS CHECK`.
3. Enforce the law in Rust through types: private fields, typestate, `BTreeMap`, owned IDs.
4. Run `spec/check.ps1`. It must print `GATE PASSED` before you commit.

## Rules

- No unit tests: no `#[test]`, no `proptest`, no `tests/`. Runtime checks go in `crates/*/examples/*_smoke.rs` and are wired into `check.ps1`.
- No `unwrap`, `expect`, `panic!` or slice indexing. The lints deny them.
- No `unsafe`, except in `crates/provider-sidecar/src/win32_job.rs`, where each block needs a `// SAFETY:` comment.
- `AppState` changes only through `AppState::reduce`. The UI only borrows it. No `Arc<Mutex<AppState>>`, no `RefCell`.
- Channels must be bounded (`mpsc::channel(256)`). Never use `unbounded_channel`.
- Never commit secrets or session files (API keys, tokens, `*.session`).
- Don't edit BLUEPRINT.md.

## Git

- `main` is protected. Every change lands through a PR, squash-merged.
- Commit with a clean tree, and keep each commit to one ticket.
