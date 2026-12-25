# Contributing to Veytron

## Process
- `main` is always releasable. Work on short-lived branches
  (`feat/...`, `fix/...`, `docs/...`) and open a PR per logical change.
- Conventional Commits, English messages. One logical change per commit,
  tests green at every commit.
- Link the issue your PR addresses (`Refs #N` / `Closes #N`).

## Quality gates (all must pass before merge)
```bash
cargo fmt --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo build --release --locked
cargo deny check
```
- Tests are written against real duties/events, not code structure.
- Every bug fix ships a regression test that was red before the fix.
- Public contract changes update the matching doc in `docs/` in the same PR.
- No `unsafe` in core/runtime/sdk; no secrets in code, logs, or manifests.

## Design source of truth
`docs/` (Baseline v3.2). Deviations need an ADR in `docs/09-adr/`.
