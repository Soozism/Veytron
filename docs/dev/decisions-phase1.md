# Phase 1 implementation decisions (weeks 1-2)

Recorded during implementation of issue #2. Baseline v3.2 remains the
source of truth; deviations are listed explicitly at the end.

## Crate choices (researched Dec 2026, crates.io/docs.rs)

| Crate | Version | Why | Alternative rejected |
|---|---|---|---|
| tokio | 1.55 | Ecosystem, Windows named pipes, signal handling; features trimmed (no `full`, no `parking_lot` which raises MSRV) | smol (smaller, weaker Windows/IPC story) |
| rusqlite | 0.44 `bundled` | Embedded SQLite 3.55, no system dependency on Windows; sync API behind store layer | sqlx (heavier, async, driver conflict) |
| serde / serde_json | 1.0.230 / 1.0.157 | JSON contract everywhere; 1.0.157 is the security floor (raw_value advisories), 1.0.229 was yanked | simd-json (mutating input) |
| clap | 4.6 derive | Subcommands, help quality; clap 5 is unstable-only | bpaf/argh (weaker UX) |
| thiserror | 2.0 | Typed library errors; anyhow only at binary edge | Box<dyn Error> in public API |
| tracing(-subscriber) | 0.1.45 / 0.3.24 | Structured spans for daemon diagnostics | log/env_logger (no spans) |
| sha2 | 0.11.3 | SHA-256 audit chain per spec (0.11.2 withdrawn) | blake3 (not SHA-256) |
| uuid | 1.30 `v7` | Sortable ids for journal/messages | ULID (less interoperable) |
| semver | 1.0.28 | Capability/protocol versions | string compare |
| directories | 6.0 | Correct per-OS data dirs, wrapped in one call site | dirs 7 (no ProjectDirs) |

## Deviations from Baseline v3.2

1. **MSRV 1.89 instead of 1.88.** Current rusqlite 0.44 and uuid 1.30
   require Rust 1.89. Per repository-and-crates.md §10 a dependency
   raising MSRV needs an ADR; this note is the record, ADR to be added
   in docs/09-adr/ with the phase-1 PR review.
2. **Store lives in `veytron-cli::store`** per repository-and-crates.md
   §3.4/§5 (runtime stays infrastructure-free), not in veytron-runtime.
3. **Daemon control channel** in this phase is pid/status/stop files;
   authenticated IPC arrives with the process-host phase. The status
   command therefore reads the store directly.
4. `veytron-testkit` package is deferred until the first multi-crate E2E
   test (process-host phase); per-crate `tests/` cover this phase.
