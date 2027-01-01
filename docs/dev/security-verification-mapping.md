# Security verification mapping (STRIDE / OWASP)

Response to issue #35 (proposal by OmidHaqi): map the existing threat
model (T1–T23, `docs/06-security/threat-model.md`) and controls to
STRIDE categories and the applicable OWASP profiles, distinguishing
verified implementation evidence (named tests in this repository)
from documented design and from open gaps. This is a development-time
assessment aid, not a certification, and it adds no runtime
dependency. The AFTA checklist's official status has not been
independently verified, so it is not used as a verification source
here.

## Trust boundaries

1. **User ↔ daemon/CLI**: interactive terminal or UI only for policy
   changes, approvals and main-agent designation (OS re-auth).
2. **Daemon ↔ tool/agent processes**: sandboxed child processes
   (Landlock + rlimits on Linux, AppContainer on Windows), path
   grants, egress only through the daemon CONNECT proxy.
3. **Daemon ↔ MCP servers**: untrusted stdio servers; annotations are
   never security input; sampling default-deny; elicitation is not
   approval.
4. **Daemon ↔ model providers**: cloud or local endpoints; privacy
   class and local-only pinning; keys only in the OS keychain.
5. **Release pipeline ↔ installed binary**: signed artifacts,
   TUF-lite update metadata, side-by-side install with rollback.

## STRIDE mapping

| STRIDE | Threats | Controls | Evidence |
|---|---|---|---|
| Spoofing | T8, T23 | IPC session token + peer PID check; designation only from interactive user channel with OS re-auth, audited | `agent_models_e2e` designation tests; `daemon_ipc` tests incl. `sec_ipc_principal_token_and_peer_pid` (missing/wrong token, peer-pid mismatch, forged principal, approval-hash binding, separate-process CLI→daemon execution) |
| Tampering | T6, T7, T14 | Package/update hash pinning, sequence + expiry + floor, hash-chained audit with `synchronous=FULL` | `update_rollback` refusal tests; `journal_audit` tests |
| Repudiation | T14 | Audit chain verification; principal chain journaled per run | `acceptance_agent_delegation`; `verify_chain` in acceptance tests |
| Information disclosure | T1, T2, T5, T21 | Path grants default-deny, egress allowlist proxy validated at connect, secrets keychain-only, privacy class + local-only pin | `egress` tests; `host_sandbox` tests; local-only tests in `agent_models_e2e` |
| Denial of service | T9, T10, T18, T19 | Resource limits, restart circuit breaker, delegation depth/cycle/parallel caps, sub-budgets | `execution`, `workflow_engine`, delegation tests |
| Elevation of privilege | T3, T4, T15, T16, T17, T20, T22 | Policy allow/ask/deny separate from capability; destructive default `ask`, unknown caller `deny`; agents cannot change policy, designate, register workflows or approve themselves; tool/model output is data, not instruction | policy/executor tests; MCP annotation tests in `mcp_adapter` |

## OWASP profile applicability

- **OWASP Agentic Applications Top 10 (2026)** — applicable.
  Excessive agency / privilege escalation: scoped grants, policy
  intersection for sub-agents, budget caps (T4, T17–T19). Tool
  misuse: capability contracts with schema validation and
  side-effect classification independent of MCP annotations (T15).
  Memory/context poisoning: provenance and quarantine of
  model-asserted facts (T11, design; partial implementation).
- **OWASP LLM Top 10 (2026)** — applicable. Prompt injection: tool,
  event, memory and sub-agent output treated as data; sensitive
  actions still pass policy + approval (T3, T20). Sensitive
  information disclosure: keychain-only secrets, local-only pinning,
  no keys in logs/audit/DB (verified in acceptance test). Excessive
  agency: as above. Unbounded consumption: token/cost/step/time
  budgets with `budget_exceeded` stop.
- **OWASP ASVS 5.0 / Top 10 (2025)** — largely not applicable: there
  is no web application or HTTP API surface in the MVP. The one
  HTTP client surface (model providers) uses TLS with webpki roots
  and sends keys only as Authorization headers. Reassess if a web UI
  or remote gateway ships.
- **AFTA** — not used; official status unverified (noted in #35).

## Open gaps (not verified, not claimed)

- Windows AppContainer confinement is implemented but not yet
  verified on a real Windows machine (issue #10); Windows tool
  launch fails closed until then.
- Release signing: no code-signing certificate yet; MSI/tarball
  signing steps exist and are documented as optional/owner-held
  (`packaging/README.md`). Update metadata signature cryptography
  is verified by the release pipeline design, not yet by the client.
- macOS has no filesystem sandbox claim; `veytron doctor` must say
  so (design requirement, unverified on macOS hardware).
- Memory provenance/quarantine (T11) and signed audit checkpoints
  with keychain anchor (T14) are partially implemented.
- No independent security assessment has been performed; this
  mapping is self-assessment against the project's own tests. An
  external review (as proposed in #35) remains welcome and is the
  reason that issue stays open.
