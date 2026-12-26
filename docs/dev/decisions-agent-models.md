# Decisions: agents, models, delegation

Scope: agent registry and main-agent designation, the built-in agent
loop (`agent.run`), `llm.chat` providers (OpenAI-compatible cloud and
Ollama), deterministic routing with privacy pinning, delegation with
sub-budgets, and wiring workflow authoring plus MCP sampling to real
`llm.chat`.

## Library research

- `keyring` 3: OS keychain on Windows (Credential Manager), macOS
  (Keychain Services) and Linux (Secret Service) behind one API.
  Chosen so API keys live only in the OS keychain, per
  `05-data/config-and-secrets.md`. There is deliberately **no**
  environment-variable fallback: the docs forbid reading model keys
  from variables such as `OPENAI_API_KEY`, and no plaintext store.
  A missing or locked backend fails closed as `secret_unavailable`.
- `rustls` 0.23 + `tokio-rustls` 0.26 + `webpki-roots` 1: TLS for
  cloud endpoints without a system OpenSSL dependency, consistent
  with the single-binary goal.
- No general HTTP client crate: model calls are JSON POSTs to two
  known endpoint shapes, so the host carries a narrow HTTP/1.1
  client (no redirects, no compression, 8 MiB response cap, chunked
  decoding, deadline + cancellation). Plain HTTP is only reachable
  for loopback endpoints because provider validation rejects
  non-loopback HTTP and rejects `locality = local` for non-loopback
  hosts. Non-2xx responses surface the status only, never the raw
  body, and the API key is scrubbed from successful response text
  before parsing.

## Design decisions

- **Designation is user-only and re-auth gated.** The manifest type
  has no main-agent field at all, and manifest parsing rejects
  `main*`, `designation`, `policy`, `grants`, `api_key` and similar
  keys before deserialization. Registration never designates.
  Designation requires an interactive user principal plus OS
  re-authentication; refusals are audited
  (`main_agent_designation_refused`), successes are persisted with
  the audit entry in one transaction
  (`main_agent_designation_changed`, with the auth method).
- **OS re-auth is fail-closed in this build.** No cross-platform OS
  re-auth integration exists yet, so the shipped
  `UnavailableReauthenticator` refuses designation honestly with
  `permission_denied` instead of faking it with a terminal prompt.
  The designation path itself (validation, fallback, audit,
  persistence) is complete and covered with an injected
  re-authenticator; wiring Windows Hello / Touch ID / polkit is the
  remaining platform work.
- **Fallback designation** follows the Baseline docs: the user may
  designate one fallback agent; it serves only when the main agent
  is missing or disabled, is never auto-substituted otherwise, and
  designation is not auto-cleared. Zero designated agents is a fully
  supported state: deterministic workflows and schedules run
  unchanged, and main-agent entry points return structured
  `agent_unavailable`.
- **Removing a designated agent** requires undesignating first, so a
  designation can never silently point at nothing (the registry doc
  reading; the storage doc's null-on-delete is not used).
- **Built-in loop has no direct IO.** Model calls and tool calls go
  through an injected invoker that re-enters the executor, so
  policy, approval, journaling and accounting apply identically.
  The model sees only the intersection of the manifest ceiling, any
  parent ceiling and policy; policy-denied capabilities are omitted
  entirely, not listed as forbidden. External content enters the
  context labelled `untrusted_data`, secret-shaped fields are
  stripped, and content is capped. A model-requested capability
  outside the filtered view is refused before the executor.
- **Budgets are reserved pessimistically.** Before each model call
  the loop reserves estimated input tokens plus the output ceiling;
  settlement commits actual tokens/cost and releases the remainder.
  Cost is settled from actual usage and an over-cap settlement
  stops the run before any further call. Delegation sub-budgets
  are carved from the parent account atomically under one lock
  (parallel cap, token/cost/step reservation and child-account
  creation in a single critical section), claimed with a
  single-use unguessable token, and settled back to the parent on
  close. Depth is capped at 3, cycles are detected on the
  principal chain, and the sub-agent's view is the intersection of
  its manifest, the parent's ceiling and policy — never looser.
- **Routing is deterministic and recorded.** Hard filters
  (enabled, pinned provider/model, locality, context window,
  tool-calling and streaming traits) run first; `local_only`
  pinning and `sensitive` classification keep only local providers
  with no silent cloud fallback (`model_unavailable` instead).
  Survivors order by blended cost, latency class, provider id and
  model name. Every candidate and rejection reason is recorded in
  the usage row's routing JSON and the `llm_chat_routed` audit
  entry, with the principal chain, tokens and cost.
- **Registration grants.** Registering an agent or model provider
  is an interactive, confirmed user action and records the matching
  policy grants (`llm.chat` / `agent.run` allow rules) so the
  system works without a second manual step; the user can tighten
  any rule afterwards with `policy set`. Manifest ceilings still
  bound what an agent can see and call.
- **Authoring and sampling use real `llm.chat`.** Workflow
  authoring drafts through the designated main agent when one is
  designated, otherwise through a direct user-principal `llm.chat`;
  with neither available it returns `model_unavailable` and
  deterministic execution is unaffected. MCP sampling routes
  through `llm.chat` under the tool principal
  (`user -> tool:<server>`), treats the server's system prompt and
  messages as untrusted data, and never exposes a provider endpoint
  or key to the server.
- **Store-backed configuration.** Agent manifests and model
  provider configs (non-secret) persist in the local store
  (migration 5) rather than a config file, matching the existing
  registry/policy persistence; system prompts are referenced by
  path or the built-in `default`, with an optional SHA-256 pin
  verified at run time.

## Deviations and limits

- OS re-authentication is not yet integrated per platform (see
  above); designation therefore cannot succeed in the shipped CLI
  until that lands. Everything downstream of a successful proof is
  implemented and tested.
- External-process agents can be registered but not executed; the
  built-in loop is the only runner, matching the issue scope.
- Streaming responses are assembled (text, tool calls, usage,
  chunk count) rather than streamed incrementally to callers.
- `model add --key-from-terminal` reads the key from a terminal
  line; echo suppression is not yet implemented. The key is stored
  only in the OS keychain and never written to config, logs,
  journal or context.
- The agent id `main` is reserved for the designated main agent in
  `agent.run` input; an agent literally named `main` cannot be
  addressed by that name.
