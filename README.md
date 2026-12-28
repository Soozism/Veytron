# Veytron

**MCP makes tools callable. Veytron makes them executable, schedulable, and composable — orchestrated by a main agent you designate, or with no agent at all.**

Veytron is a local-first, LLM-optional personal-assistant runtime written in Rust.
It sits on top of the Model Context Protocol (MCP) and adds the layer MCP does not have:
an independent execution engine. A capability can be invoked by the user, a schedule,
an event, a deterministic workflow, or an agent — all through one execution path,
under one policy, with a full audit journal. No LLM is required for anything to run.

> **Status: design phase.** There is no code yet. This repository currently contains
> the complete architecture and product documentation (Baseline v3.2), which has been
> through two rounds of critical review. Implementation starts with a narrow
> vertical-slice MVP; see the roadmap below.

## Why

MCP is a protocol, not a runtime. It has no scheduler, no triggers, no workflows,
and no opinion about *when* or *why* a tool should run — execution only happens when
a client decides to call. That makes every automation depend on an agent being awake,
paying tokens, and choosing correctly.

Veytron inverts that:

- **Your main agent orchestrates.** You register agents and designate one of them as
  the main agent; it delegates to other agents, models, and tools under scoped grants.
  There is no built-in core agent, and the designation is yours to change anytime.
- **Deterministic first.** Schedules, events, and workflows execute tools directly,
  with no agent required; agents are optional callers among five.
- **Models are tools.** `llm.chat`, `llm.vision`, `llm.embed`, and `llm.transcribe`
  are capabilities with multiple cloud and local providers, routed deterministically
  by cost, latency, and privacy class.
- **Local-first.** The daemon, tools, data, and journal live on your machine.
  The server is optional and never sees plaintext.
- **Policy before execution.** Every invocation passes an allow / ask / deny policy
  keyed by capability side-effects and caller, with approval bound to the exact
  request hash and a tamper-evident audit journal.
- **MCP-native, not MCP-replacing.** Existing MCP servers plug in through an adapter
  and become providers. A native protocol exists only for long-lived, event-producing
  tools that MCP cannot express.
- **Polyglot tools, Rust core.** Tools can be written in any language and run
  out-of-process under per-OS sandboxing; the core is a single Rust daemon.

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

## MVP

The first release is a narrow vertical slice, not a platform:

- Rust daemon + CLI (Windows primary, Linux second)
- MCP adapter over stdio (existing servers become providers)
- One native long-lived event tool (activity tracker: app + duration only)
- One deterministic workflow (work session → daily report), running unattended
  inside its approved scope
- Agent registry with user-designated main agent, `llm.chat` with cloud + Ollama providers,
  and delegation to a sub-agent in the acceptance scenario
- Policy, approval, and audit from day one; SQLite only; signed packaging

Out of scope for the MVP: desktop UI, mobile, remote sync, knowledge graph,
analytics store, message bus, durable workflow engine.

## Documentation

The full design set lives in [`docs/`](docs/README.md): overview, architecture,
domain contracts, runtime semantics, integration (MCP mapping, native protocol,
SDK, process host), data, security, product, engineering, ten ADRs, and reference
(error catalog, state machines, acceptance checklist).

The design documents are currently written in Persian, the maintainer's working
language; public-facing docs, issues, and the README are English. English
translations of the design set are welcome contributions.

## Roadmap

1. **Week 0** — name and trademark check, repository, license
2. **Weeks 1–14** — vertical-slice MVP (part-time pace), exit criteria per week
   in [`docs/07-product/mvp-vertical-slice.md`](docs/07-product/mvp-vertical-slice.md)
3. **After MVP** — stages gated on measured need, not architecture dependency:
   desktop UI (GPUI, the same UI library as Veyhost — ADR 0012), HTTP MCP + OAuth, remote devices, knowledge layer

## Contributing

The project is in the design phase; the most valuable contributions right now are
design review, MCP ecosystem knowledge, and English translation of the docs.
Please open an issue before large changes. Code contributions open with the MVP.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
