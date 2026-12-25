# Decisions: registry, catalog, policy, executor, built-ins

- No new dependencies: executor uses the existing Tokio runtime
  (semaphores, timeout, spawn_blocking for the approval channel);
  cancellation is a small Notify-based token instead of tokio-util.
- JSON Schema validation is a documented subset (type, required,
  properties, additionalProperties, items, enum, length and numeric
  bounds). Full Draft 2020-12 validation arrives with external providers,
  whose schemas are checked at install time.
- Built-in transforms declare side effect `none` (pure computation per
  the capability contract), not `read`: they read no state. Allowlist:
  `text.trim.generate`, `text.case.generate`, `json.canonical.generate`.
- Policy changes are interactive-TTY-only with explicit confirmation and
  audit. OS re-authentication is not yet available cross-platform; it is
  a known gap to close with the platform security work, not faked here.
- Capability execution currently runs in the CLI process against the
  daemon store; the pipeline, policy, journal and audit are the same
  ones the daemon IPC channel will use.
- Approval wait cap is 120 s and never consumes the execution deadline.
  A timed-out non-idempotent invocation journals `unknown`.
