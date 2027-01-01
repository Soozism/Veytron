# Acceptance and performance report

Issue #28. Both MVP acceptance scenarios run end to end with local
mocks/fixtures (no real external calls, no real keys), and the
performance budgets from `docs/10-reference/acceptance-checklist.md`
section 7 are measured with the method stated per number. Numbers
are from the development VM below, not from a Windows machine or a
Raspberry Pi; those profiles remain unmeasured and are not claimed.

Measurement machine: Linux x86_64 (kernel 7.0.0-58-generic), AMD EPYC
9D25, 4 vCPU available to the VM. Release build:
`cargo build --release --locked -p veytron-cli` (thin LTO,
codegen-units 1).

## Acceptance scenarios

`crates/veytron-cli/tests/acceptance.rs`:

- `acceptance_deterministic_no_agent` — daily-report workflow fires
  from its schedule (18:30 Asia/Tehran) with no agent registered or
  designated, writes the report from seeded activity sessions, audit
  chain verifies, run succeeds with zero model cost. **Pass.**
- `acceptance_agent_delegation` — user designates a main agent
  (re-auth, audited), main delegates to a sub-agent through a mock
  OpenAI-compatible provider, final answer returns, three `llm.chat`
  accounting rows carry the `user -> main -> sub` principal chain,
  and the fixture provider key appears in neither audit nor the
  database file. **Pass.**

Update/rollback acceptance (`tests/update_rollback.rs`, 5 tests):
side-by-side install + pointer flip + rollback; replayed, expired,
unsigned/unpinned and hash-tampered metadata refused with nothing
installed; below-floor install/rollback refused; contract-migration
guard blocks rollback until the backup-restore data-loss window is
explicitly accepted; failed self-test rolls back automatically.
**Pass.** The same flow was also run through the real CLI binary
(install 0.1.0, install 0.2.0, status, rollback, replay refused).

Linux package acceptance: `packaging/linux/build-linux.sh` built the
tarball and `.deb`; the tarball was extracted into a clean home
directory, `install.sh` installed per-user with no admin
(`~/.local/lib/veytron/versions/0.1.0`, `current` symlink,
`~/.local/bin/veytron`, XDG autostart fallback written), and the
installed binary's `doctor` reported sandbox level `enforced` with
Landlock filesystem/network and rlimit primitives, no degraded
primitives hidden. **Pass on this machine.**

Windows MSI acceptance is **not** claimed: the WiX definition and
build/sign script are in `packaging/windows/`, but no Windows
machine, WiX toolset or code-signing certificate was available here.
Clean-install verification and signing remain owner/Windows steps
(issue #25 stays open for exactly that).

## Performance budgets

| Metric | Budget | Measured | Method |
|---|---|---|---|
| Binary size (daemon+CLI, one binary) | ≤ 40 MiB | **12.67 MiB** (13,287,224 B) | release artifact size |
| Cold start | ≤ 300 ms | **2.9 ms** p50 (`--version`, n=20); **11 ms** daemon start to status file | process spawn timing; status-file poll |
| Idle RSS | ≤ 60 MiB | **9.7 MiB** (9,976 KiB, stable) | `/proc/<pid>/status` VmRSS after 2 s and 12 s |
| Idle CPU | < 0.5% of one core (5 min avg) | **0.20%** over 10 s (2 scheduler ticks; granularity-limited, indicative only — the full 5-minute average was not run) | `/proc/<pid>/stat` utime+stime delta |
| Local invocation overhead p95 | ≤ 5 ms | **0.133 ms** p95 (p50 0.102 ms, n=200) | `examples/perf_probe.rs`: full executor pipeline (resolve, policy, journal, audit, builtin) in-process on a real SQLite store |
| Event dispatch p95 | ≤ 10 ms | **0.057 ms** p95 (p50 0.038 ms, n=200) | durable event publish in the same probe |

Package artifact sizes from the same build: Linux tarball
5,443,095 B (5.19 MiB), `.deb` 4,386,228 B (4.18 MiB), with SHA-256
sums in `dist/SHA256SUMS` at build time (artifacts are build
outputs, not committed).

Not measured here: Raspberry Pi 4 profile (RSS ≤ 60 MiB, cold start
≤ 800 ms), Windows cold start/RSS, macOS anything, and the
5-minute idle-CPU average. CI relative benchmarks with a 10%
regression cap (acceptance checklist) are also not yet wired; CI
activation itself is still pending owner action.

## Security verification summary (issue #35)

Full mapping in `docs/dev/security-verification-mapping.md`: STRIDE
categories mapped to threats T1–T23 with named-test evidence, OWASP
Agentic and LLM Top 10 applicability, ASVS/Top 10 largely
not-applicable (no web surface), AFTA not used (official status
unverified). Open gaps are listed there honestly — Windows
AppContainer unverified on real hardware, no signing certificate
yet, macOS sandbox claim absent, no independent assessment yet —
which is why #35 remains open for the proposed external assessment.

## Phase 7 named-test traceability (2026-12-28, issue #97)

`crates/veytron-cli/tests/acceptance_named.rs` adds the checklist's
own named tests where behavior is provable on Linux:
`sec_default_policy_destructive_ask_unknown_deny`,
`sec_agent_cannot_escalate`, `sec_mcp_annotations_never_security_input`,
`mvp_activity_tracker_app_duration_only`,
`mvp_policy_audit_from_first_run`,
`data_migration_fresh_drifted_idempotent`,
`data_backup_restore_clean_install`, `data_owner_device_provenance`,
`contract_resolver_deterministic_replayable`,
`architecture_dependency_rules`, `fuzz_corpus_replay_no_panic`,
`release_archive_extraction_hardened`. Earlier named tests:
`sec_ipc_principal_token_and_peer_pid` (daemon_ipc.rs),
`sec_audit_tamper_evident_fail_closed` (cli_audit_events_grants.rs).
Behavior for the remaining checklist items is covered by the
feature suites of phases 1-6 (policy_rules, workflow_engine,
scheduler, events_activity, mcp_adapter, native_tool,
data_observability, agent_models_e2e, host_sandbox, egress,
update_rollback) under descriptive names; the checklist is ticked
only where a named test or a named suite proves the item.

Still open, explicitly not claimed: Windows/macOS real-hardware
verification (Hello, AppContainer, named pipe, foreground source),
performance budgets on reference hardware, MSI signing (#25),
independent security assessment (#35), CI activation (maintainer
moves `docs/dev/ci-workflow.yml` to `.github/workflows/ci.yml`),
production update-signing key, and the section 9 public-release
manual items.

## Windows real-hardware verification (2026-12-28)

Verified by the maintainer on his Windows PC against `dev`:
clean build (after PR #99/#100), `doctor` reports sandbox level
`enforced` (AppContainer + Job Object, degraded notes stated),
activity source reads the real foreground app (`Code`), agent
registration and main-agent designation succeed through Windows
Hello, cancelling Hello refuses with `permission_denied` and
leaves the prior designation untouched, absent Hello fails closed
with setup guidance, daemon start/status/stop work, and JSON
inputs tolerate a PowerShell UTF-8 BOM (PR #101). Still unverified:
macOS, polkit success path on a Linux desktop, MSI signing (#25),
independent security assessment (#35).
