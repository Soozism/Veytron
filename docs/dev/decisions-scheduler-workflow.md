# Decisions: scheduler, workflow engine, daily report, authoring

Scope: issues #17 (scheduler), #18 (workflow engine), #19 (daily report
end to end), #33 (natural-language authoring). Design references:
`docs/03-runtime/scheduler.md`, `docs/03-runtime/workflow.md`,
`docs/09-adr/0009-scheduler-time-semantics.md`,
`docs/07-product/mvp-vertical-slice.md` §3.

## Library research

- **Timezone/DST: `jiff` 1.1** (BurntSushi; used by uv/Cargo). Chosen
  over `chrono` + `chrono-tz` because ambiguity is explicit in the API
  (`AmbiguousOffset::Gap/Fold`), the tzdb comes from the system on Unix
  and is bundled on Windows (`tzdb-bundle-platform`), and civil vs
  instant types cannot be confused. `chrono-tz` embeds its tzdb copy in
  every binary and goes stale between crate updates.
- **Cron: own five-field parser** in `veytron-runtime::scheduler`
  instead of a cron crate: the contract is narrow (no seconds field, no
  wrap-around ranges per ADR 0009, names for month/weekday, standard
  dom/dow OR semantics) and occurrence identity/DST policy integration
  is the hard part, which no cron crate provides.
- No new workflow/LLM crates: the engine is a sequential step list by
  design (workflow.md §1), and `llm.chat` is an injected interface
  until the agent/model group provides real providers.

## Decisions and deviations

- **DST gap default is `skip`** (ADR 0009), not scheduler.md's table
  default `shift_forward`. The ADR locks the semantics and calls
  `skip` the safe default; a schedule opts into `shift_forward`
  explicitly. Shifted runs fire at the first valid instant after the
  gap (02:30 → 03:00), journaled with `dst=gap_shifted`.
- **Occurrence identity** is `schedule_id@scheduled_at_ms`; the
  idempotency key is `schedule:<occurrence_id>` for capability targets
  and the run's unique `occurrence_id` for workflow targets. Claiming
  occurrences (fire records + `next_fire_at` advance) is one SQLite
  transaction guarded by the expected previous `next_fire_at`, so a
  crash or concurrent tick cannot duplicate or silently lose an
  occurrence.
- **Missed-run records**: every materialized skipped occurrence gets an
  explicit `skipped` record; for backlogs beyond the materialization
  window the record carries the total skipped count in its detail.
- **Overlap** counts claimed-but-unfinished occurrences as running.
  Queued occurrences fire on a later tick once the slot frees.
- **Approved sensitive scope** is derived at registration from the
  input template: literal fields are exact, string templates keep
  their fixed prefix/suffix and the variable middle may not contain a
  path separator or `..`, references are recorded explicitly. A
  resolved input outside the scope falls back to interactive approval
  (denied unattended); policy `deny` is never overridden by scope.
- **Approval denial** stops the run with no new side effects and
  compensates prior succeeded steps that declared compensation;
  prior steps without compensation are reported, not hidden.
- **Compensation precondition** `created_by_this_step`: skipped when
  the step output says `created: false`; the output `sha256` is passed
  as `expected_sha256` and the file provider refuses hash-mismatched
  deletes, so a pre-existing or user-modified file is never removed.
- **Unknown outcomes**: a non-idempotent step with an unknown outcome
  (including crash-after-intent found on resume) stops the run in
  `waiting` for a user decision; keyed/idempotent steps resume with
  the same idempotency key (`run_id:step_id`).
- **Step outputs** over 1 MiB are stored as a blob with a handle in
  the step journal, resolved back on load; never truncated.
- **Condition steps** jump with `skip_to` (later step) or end the run
  successfully; jumped-over steps are journaled `skipped`.
- **Agent steps** invoke `agent.run@1` through the executor with the
  mandatory budget and output schema; no agent provider exists yet, so
  they fail `agent_unavailable`/`unavailable` honestly. Main-agent
  schedule targets queue with TTL or fail `agent_unavailable`;
  deterministic schedules are unaffected.
- **Authoring**: draft is a separate type from `RegisteredWorkflow`;
  only registered definitions execute, schedule, or event-trigger.
  Validation errors are structured and feed a bounded repair loop
  (3 attempts). Approval re-validates against the current registry and
  policy. Authoring cost (model/tokens/cost) is recorded per draft;
  deterministic execution records zero model cost. With no model
  configured, `workflow draft` reports `model_unavailable`.
- **Daily report** providers are first-party local (`veytron-local`,
  trust T1): `activity.session.read`, `report.daily.generate`,
  `file.text.write`, `file.text.delete`. The file provider refuses
  relative paths, `..` components and symlinks, writes atomically, and
  reports `created` + SHA-256 for compensation.
- **Daemon** resumes incomplete runs at startup, ticks on due
  occurrences, on a 30 s clock-check wake, and immediately on a
  wall/monotonic jump (sleep/wake). It does not wake the machine.

## Known gaps

- No persisted MCP registration: a scheduled workflow with an MCP step
  needs the MCP session connected in the same process (daemon-hosted
  MCP sessions land with persisted registration). The e2e test connects
  the fixture server in-process.
- No real `llm.chat` provider or main agent yet (agent/model group);
  authoring is exercised through the injected interface with a test
  double, and the CLI reports `model_unavailable`.
- `wait_event` polls the durable events table (100 ms) inside its
  deadline; event-offset subscription semantics arrive with the event
  trigger work.
- Windows not verified here; process host still fails closed for
  third-party providers on Windows until AppContainer (#10). `jiff`
  bundles the tzdb on Windows.
- CI definition still at `docs/dev/ci-workflow.yml` pending owner
  activation.
