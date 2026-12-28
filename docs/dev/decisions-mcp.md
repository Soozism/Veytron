# Decisions: MCP adapter

## Library choice

- `rmcp` is the official Rust MCP SDK. The current crates.io release
  at implementation time is **3.17.0**; the workspace pins it exactly
  (`=3.17.0`) because the crate has shipped several breaking major
  releases in quick succession and an unpinned upgrade could change
  negotiation behaviour silently.
- Only the `client` and `transport-async-rw` features are enabled: no
  server, no HTTP transport, no macros, no auth stack. Streamable
  HTTP and OAuth stay out until a remote-server design exists.
- No hand-rolled JSON-RPC client was needed: rmcp meets the protocol
  pins (below) and its stdio transport caps one message line at
  16 MiB by default, matching the adapter limit. The adapter sets the
  cap explicitly anyway.

## Protocol pinning

- rmcp 3.17 knows `2024-11-05`, `2025-03-26`, `2025-06-18`,
  `2025-11-25` and `2026-07-28`, and its default is the newest. The
  adapter does not accept that default: the client offers
  `2025-11-25`, declares support for exactly `2025-11-25` and
  `2025-06-18` (custom `Service::supported_protocol_versions`), and
  re-checks the negotiated version after the handshake. Anything else
  closes the connection as `protocol_unsupported` before discovery.
- The legacy `initialize` lifecycle is used deliberately; the
  sessionless lifecycle of newer revisions is not offered.

## Mapping decisions

- Tool capability ids are `mcp.<server_id>.<tool>` and resource ids
  `mcp.<server_id>.resource.<name-or-hash>`. External names are
  sanitized into id segments; when sanitization changes a name, a
  short hash suffix prevents collisions between distinct names. The
  `mcp.*` namespace is exempt from the capability verb list in
  `veytron-core`, because the last segment is the provider's own tool
  name.
- Side effect is a single class in the capability contract, so the
  conservative untrusted default is represented as `destructive`
  (the most severe class, above `external`) plus `non_idempotent`
  and trust tier T3. Annotations are never read for classification.
- Resource capabilities are `read` + `idempotent` by contract, with
  the URI allowlist as the boundary; the policy matrix still tightens
  untrusted (T3) reads to `ask`.
- Descriptor hash covers name, title, description, input/output
  schemas, annotations and metadata. A hash change bumps the internal
  descriptor version, encoded as the contract minor version
  (`1.<descriptor_version-1>.0`), emits `capability.changed`, and
  voids any downgrade grant bound to the old hash.
- Tool output is wrapped as
  `{content, structured_content, untrusted: true, descriptor_hash}`
  so downstream consumers always see the untrusted label and the
  exact descriptor that produced it. `structuredContent` is validated
  against the declared output schema when one exists.
- Raw `tools/call` and `resources/read` requests are sent through
  rmcp's cancellable-request API instead of its convenience methods,
  so no response cache can substitute a stale result for a failed
  invocation, and cancellation/timeout sends
  `notifications/cancelled` for exactly one request id.

## Sampling and elicitation

- Sampling capability is declared (without tools/context support) so
  servers ask and receive a policy answer instead of assuming. The
  gate order is: per-server policy (default deny), tools/toolChoice
  refusal, `includeContext` other than `none` refusal, token ceiling
  (`budget_exceeded`), message-size budget, then the injected
  `SamplingRouter`, which is the `llm.chat` capability path. Until an
  `llm.*` provider exists the router answers `model_unavailable`.
  Model preferences from the server are dropped, never forwarded.
- Elicitation form schemas are scanned for credential fields (names,
  titles, descriptions, `format: password`) and refused with
  `policy_denied` before the user sees them. URL mode requires an
  https public destination. The answer deadline is 120 s by default;
  expiry declines. Elicitation acceptance grants nothing: executor
  approval happens before dispatch and is a separate channel.

## Known gaps

- MCP server registrations are not persisted: `veytron mcp
  discover|run` confirms the command and discovers on each run.
  Persistent registration, daemon-hosted sessions and restart/backoff
  supervision of MCP providers are not wired yet.
- No network egress grant for MCP servers: discovery and execution
  share one sandboxed process, so granting egress would also grant it
  during the discovery handshake. Servers needing network access wait
  for an explicit grant flow. Secrets are likewise not delivered to
  MCP servers yet (no environment inheritance by design).
- JSON Schema validation is fail-closed. The runtime validator
  enforces the structural Draft 2020-12 subset exactly (type incl.
  arrays, enum/const, numeric and size bounds, properties/required/
  additionalProperties with or without properties, items/prefixItems,
  contains, uniqueItems, allOf/anyOf/oneOf/not/if-then-else, boolean
  schemas, local `$ref`/`$defs`). Keywords outside that subset —
  `pattern`, `format`, `patternProperties`, `unevaluated*`, external
  or dynamic references, content keywords, any unknown keyword — and
  malformed keyword values or non-object/non-boolean schemas are
  refused explicitly at workflow registration and again before
  dispatch at invocation, never silently ignored. At MCP discovery
  only the offending tool is dropped (audit warning
  `mcp_tool_schema_rejected` plus a `ToolSchemaRejected` event);
  the rest of the server stays usable. Unused `$defs` entries
  constrain nothing and do not reject a schema. Validation work is
  bounded: composition over shared `$ref` targets is memoized per
  (schema, value) pair and a step budget fails closed instead of
  hanging on exponential schemas. No
  JSON Schema library was added: the enforced subset covers the
  schemas built-ins, manifests and typical MCP tools declare, and a
  full validator would still need a policy for `pattern`/`format`
  assertion and external reference resolution; explicit refusal is
  the safer contract until that policy exists. This is a recorded
  deviation from the capability contract's blanket "Draft 2020-12"
  wording: conformance is subset-plus-refusal, not full-draft.
- Resource URI host checks are lexical: a public hostname that
  resolves to an internal address (DNS rebinding) is not detected
  here, because the adapter performs no DNS resolution and the server
  performs the read inside its sandbox. The optional host allowlist
  narrows this where configured.
- Prompts are not surfaced as agent templates yet, resource
  subscriptions do not emit `resource.changed` events yet, and
  progress notifications are not forwarded to invocation status.
- Windows: third-party providers fail closed in the process host
  until AppContainer confinement exists, so MCP servers do not launch
  there yet.
