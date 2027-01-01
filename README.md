# Veytron

**MCP makes tools callable. Veytron makes them executable, schedulable, and composable — orchestrated by a main agent you designate, or with no agent at all.**

Veytron is a local-first, LLM-optional personal-assistant runtime written in Rust.
It sits on top of the Model Context Protocol (MCP) and adds the layer MCP does not have:
an independent execution engine. A capability can be invoked by the user, a schedule,
an event, a deterministic workflow, or an agent — all through one execution path,
under one policy, with a full audit journal. No LLM is required for anything to run.

> **Status: MVP implemented on `main`.** The vertical-slice MVP is built and merged:
> a six-crate Rust workspace (core, runtime, SDK, CLI/daemon, desktop UI, adapter),
> with the full workspace test suite green (338 tests at the `dev` head that was
> merged). Development continues on `dev`; `main` receives merges when the maintainer
> judges the state stable. This is early software — see "Known limits" below before
> relying on it.

## Why

MCP is a protocol, not a runtime. It has no scheduler, no triggers, no workflows,
and no opinion about *when* or *why* a tool should run — execution only happens when
a client decides to call. That makes every automation depend on an agent being awake,
paying tokens, and choosing correctly.

Veytron inverts that:

- **Your main agent orchestrates.** You register agents and designate one of them as
  the main agent; it delegates to other agents, models, and tools under scoped grants.
  There is no built-in core agent, and the designation is yours to change anytime.
  Designation and other sensitive changes require OS re-authentication
  (Windows Hello on Windows, polkit on Linux) and fail closed without it.
- **Deterministic first.** Schedules, events, and workflows execute tools directly,
  with no agent required; agents are optional callers among five. Removing the main
  agent does not stop deterministic automation.
- **Models are tools.** `llm.chat` is a capability with cloud (OpenAI-compatible)
  and local (Ollama) providers, routed deterministically with privacy classes —
  sensitive data is never routed to a cloud provider, and local-only pinning is
  enforced. Further model capabilities are tracked as post-MVP issues.
- **Local-first.** The daemon, tools, data, and journal live on your machine.
- **Policy before execution.** Every invocation passes an allow / ask / deny policy
  keyed by capability side-effects and caller, with approval bound to the exact
  request hash and a tamper-evident, hash-chained audit journal.
- **MCP-native, not MCP-replacing.** Existing MCP servers plug in through a stdio
  adapter and become providers. Server annotations are never trusted as security
  input; untrusted tools default to the most restrictive classification. A native
  protocol exists for long-lived, event-producing tools that MCP cannot express.
- **Polyglot tools, Rust core.** Tools can be written in any language and run
  out-of-process under per-OS sandboxing (AppContainer on Windows, Landlock on
  Linux) with path/network grants and an egress proxy; the core is a single
  Rust daemon.

## How it works

```text
User ──────┐
Schedule ──┤
Event ─────┼──▶ Policy ──▶ Executor ──▶ Provider ──▶ MCP server
Workflow ──┤      │           │                     native tool process
Agent ─────┘      ▼           ▼                     built-in transform
              Approval     Journal (intent → outcome, audit chain)
```

- **Capability** — a versioned contract: schema, side-effect class, idempotency,
  streaming mode, error kinds. Callers depend on capabilities, never on tools.
- **Provider** — an implementation of a capability: an MCP server, a native
  long-lived process, or a built-in transform. The resolver picks deterministically
  and records its inputs in the journal.
- **Registry / Catalog** — the registry is the source of truth; the catalog is a
  derived, per-principal filtered read model agents and UIs browse.
- **Events** — durable subscriptions with at-least-once delivery, explicit offsets,
  and acknowledgements after durable commit.
- **Workflows** — deterministic step graphs with idempotency keys, stored step
  outputs, compensation, and definition-level trust approved once at registration.
  Workflows can be authored in natural language: a model drafts the workflow,
  Veytron validates it against registered capabilities and policy, you approve it,
  and from then on it executes deterministically with no model in the loop.

## What is implemented

- Rust daemon + CLI (Windows primary, Linux second) and a GPUI desktop UI
- Capability registry/catalog, policy engine with hash-bound approval, executor
  with deadlines and cancellation, write-ahead journal and audit chain on SQLite
- MCP adapter over stdio with a strict trust model (annotations never trusted,
  sampling denied by default, elicitation is not approval)
- Process host with per-OS sandboxing, grants, and an egress proxy
- Scheduler with timezone/DST handling and missed-run policies; deterministic
  workflow engine; natural-language workflow authoring with user approval
- Agent registry with user-designated main agent, built-in agent loop,
  `llm.chat` with cloud + Ollama providers, delegation with sub-budgets,
  depth cap, and cycle detection
- Durable events, activity tracker (app + duration only; window titles opt-in)
- Linux packaging (tarball/deb), side-by-side update with rollback, MSI definition

## Known limits

Honest list, tracked in open issues:

- The Windows MSI is not code-signed yet; signing needs a certificate, and
  unsigned builds are labeled as such.
- No independent security assessment has been done; the current security
  verification mapping is a self-assessment.
- Post-MVP work (more model providers and capabilities, remote MCP + OAuth,
  tool store, presence/camera capabilities, and more) is tracked as feature
  issues, not yet implemented.
- Early software: expect rough edges, and keep backups of your data directory.

## Documentation

The full design set lives in [`docs/`](docs/README.md): overview, architecture,
domain contracts, runtime semantics, integration (MCP mapping, native protocol,
SDK, process host), data, security, product, engineering, ADRs, and reference
(error catalog, state machines, acceptance checklist).

The design documents are currently written in Persian, the maintainer's working
language; public-facing docs, issues, and the README are English. English
translations of the design set are welcome contributions.

## Contributing

Issues are feature/change deliverables — one deliverable per issue, with context,
scope, and acceptance criteria. Development happens on feature branches merged
into `dev` by pull request; `main` only receives merges the maintainer judges
stable. Please open an issue before large changes.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
