# Decisions: process host, sandbox, egress, events, activity

Scope: grants, out-of-process provider hosting, Linux sandboxing,
egress proxy, durable/ephemeral events, foreground-activity sessions,
and the `doctor` report. Design sources:
`docs/04-integration/process-host.md`,
`docs/04-integration/native-protocol.md`,
`docs/06-security/sandbox-and-permissions.md`,
`docs/03-runtime/events.md`.

## Dependencies

- `landlock` 0.4 and `rlimit` 0.11, Linux-only (`cfg(target_os =
  "linux")`); `nix` 0.31 (`signal`, `process`), Unix-only. All are
  safe APIs: the workspace `unsafe_code = "forbid"` rule is intact.
- Tokio features extended with `net`, `io-util`, `process`, `fs`.
- No other new dependencies. The egress proxy, event store and
  activity tracker are built on Tokio and the existing SQLite store.

## Grants

- `PathGrant { path, write }`, `NetworkGrant { domain, port,
  allow_localhost }`, `GrantSet`. Domain matching is exact or
  `*.suffix` (subdomains at any depth, never the suffix itself),
  case-insensitive, trailing dot ignored; the port must match.
- Path checks canonicalize both sides, resolving the existing prefix
  of a not-yet-created file, so a symlink inside a granted tree that
  points outside it is denied, as is a `..` climb out of the tree.
  This is a user-experience check only; kernel confinement is the
  enforcement, per the design docs.

## Process host

- Providers spawn from argv without a shell, environment cleared to
  a fixed minimal `PATH` plus `LANG`, proxy variables only when a
  network grant exists, working directory = the provider's own data
  dir, stdin/stdout carrying the native protocol framing from
  `veytron-sdk`.
- Handshake: `hello` with offered protocol versions, expected
  provider id and instance id; `hello_ack` must confirm the id and a
  negotiable version (`negotiate_version`, exact-major), then
  `describe`/`describe_result`. A claimed id mismatch kills the tree.
- Invocations are multiplexed by `request_id` (with `in_reply_to`
  accepted as an alias), progress frames do not consume the pending
  slot, `cancel` is a protocol message, and a deadline expiry sends
  cancel before returning `Timeout`.
- Stderr is read into a 64 KiB capped tail with a dropped-byte
  counter; the sandbox helper's report/denial marker lines are
  extracted, not mixed into provider logs.
- Shutdown sends the protocol `shutdown` message, waits the drain
  period, then terminates the whole process group (SIGTERM, then
  SIGKILL on Unix). Killing only the main process is never done.
  Children that create their own session escape the group; that is a
  known limitation of process-group supervision.
- A crash or framing violation fails every pending invocation with
  structured `provider_unavailable`; the host survives, later calls
  fail fast, and nothing is replayed automatically.
- Restart policy is pure logic over injected timestamps: backoff
  1 s doubling, capped at 5 minutes; 5 crashes inside 10 minutes
  open the circuit breaker with a trial restart after 15 minutes or
  a manual reset; 10 minutes of continuous healthy running resets
  the counters. Jitter is left to the supervisor that schedules the
  restart, so the policy itself stays deterministic and testable.

## Linux sandbox

- Confinement is applied by re-executing the `veytron` binary as the
  hidden `__sandbox-exec` helper (absent from `--help`, handled
  before clap and before the async runtime). The helper applies
  rlimits and Landlock to itself, reports the enforced level on
  stderr, then `exec`s the provider argv, so pid and process group
  are the ones the host supervises. The spec travels as JSON in argv;
  it contains grants and paths, never secrets.
- Landlock requests ABI v5 rights in best-effort compatibility mode.
  Rules: `/usr`, `/lib`, `/lib64`, `/bin`, `/sbin` read+execute;
  `/etc` read; `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/urandom`,
  `/dev/random` read+write+ioctl; `/proc/self` read (same pid across
  `exec`, so only the provider's own entry); data dir full access;
  package dir and entrypoint read+execute; granted paths read or
  read+write (write grants do not add execute). Everything else is
  denied, including other tools' data dirs and the user's home.
- Network: TCP bind is never granted. TCP connect is granted only
  to the egress proxy port, and only when a network grant exists.
  Landlock filters by port, not by address, so a provider could
  reach a different host that happens to listen on the proxy's port
  number; that is a real limitation of the primitive, recorded here
  rather than papered over. The grant allowlist itself is enforced
  by the egress proxy.
- rlimits: `RLIMIT_AS` (1 GiB default; an address-space cap, not an
  RSS cap), `RLIMIT_CPU` (120 s), `RLIMIT_NOFILE` (256),
  `RLIMIT_CORE` (0). No cgroup or namespace confinement is claimed:
  CPU-rate and memory-RSS ceilings need cgroups v2 delegation, which
  is not applied here.
- `SandboxReport { level, primitives, degraded[] }` is measured by
  the process that applied the restrictions. Level is `enforced`
  only when filesystem confinement and TCP port confinement are both
  in force (kernel ABI v4 or newer); below that it is `degraded`
  with the missing primitive named, and with no Landlock at all it
  is `unavailable`. Partial enforcement of newer rights is listed
  in `degraded` even when the level is `enforced`.
- Degraded policy: `Deny` is the default for third-party providers —
  the helper refuses to `exec` when required primitives are not
  enforced, and the host surfaces `sandbox_unavailable`. `Warn`
  launches with the degraded level labeled in the report; it exists
  for explicit user acceptance, not as a silent fallback.

## Windows and other platforms

- Windows: `AppContainer` confinement is not implemented yet, so
  launching a third-party provider fails closed with
  `sandbox_unavailable` instead of running unsandboxed, regardless
  of the degraded policy. `doctor` reports level `unavailable` with
  the reason. Process-tree kill on Windows needs a Job Object and
  arrives with the `AppContainer` work; `kill_process_tree` is a
  documented no-op there until then.
- Other non-Linux platforms follow the same rule under the default
  `Deny` policy; `Warn` (or a first-party provider) launches
  directly with the report labeled `unavailable`, never dressed up
  as confinement. No filesystem-sandbox claim is made for macOS.

## Egress proxy

- Tokio TCP listener on `127.0.0.1` with an ephemeral port; HTTP
  `CONNECT` tunneling only, request head capped at 16 KiB.
- Order of checks: grant allowlist (domain and port) first, then
  DNS resolution by the daemon, then validation of *every* resolved
  address, then connect to the validated IP literal. The name is
  never resolved twice, which is what closes DNS rebinding and
  check/connect races. One blocked address in the answer poisons
  the name.
- Blocked destinations: private, link-local, CGNAT, documentation,
  benchmarking, multicast, broadcast, reserved and unspecified
  addresses, IPv6 unique-local/link-local/documentation, and
  IPv4-mapped IPv6 forms of any of those. Loopback is allowed only
  when the matching grant sets `allow_localhost`, and that flag
  never extends to private LAN addresses.
- Responses: non-allowlisted or blocked destination `403`,
  non-`CONNECT` method `405`, resolution/connect failure `502`.
  Plain-HTTP proxying and SOCKS are not implemented; a protocol
  that cannot use `CONNECT` gets no network grant path.

## Durable and ephemeral events

- Store migration v3 adds `events`, `event_offsets`,
  `event_dead_letters`, `activity_sessions`, plus `event_retention`
  recording the purged horizon per (topic, publisher, epoch) so a
  lagging subscriber gets an explicit `offset_expired` error
  instead of a silent gap.
- Publish validates at the boundary: lowercase dotted topic,
  `veytron.*` reserved for runtime publishers, sequence from 1,
  payload capped at 256 KiB. Outcomes are `Stored` (only after the
  insert commits), `Duplicate` (same `event_id` or same
  publisher/epoch/seq), or `Rejected` with a reason. Payload hash is
  SHA-256 over the canonical JSON.
- Delivery is at-least-once: polling never advances the offset,
  `ack` moves it forward and clears the failure counter, `nack`
  holds the offset for redelivery and dead-letters with the reason
  at 5 consecutive failures, advancing past the poison event.
  Ordering is per publisher; the offset key is (subscriber, topic,
  publisher) as specified, so a publisher epoch rollover needs an
  explicit offset reset by the subscriber — recorded here as a
  known constraint of the offset shape.
- A subscriber with no offset row starts from the beginning of
  retention. Retention purge deletes by receive timestamp and
  records the horizon in the same transaction.
- Ephemeral delivery is a bounded queue (1024) with drop-oldest, a
  lifetime dropped counter, and an explicit gap report that is
  consumed once. Exactly-once is never promised anywhere.

## Activity sessions

- `SessionTracker` is pure logic: an app switch ends the open
  session with a computed duration; a title change inside one app
  does not split it. Window titles are retained only under explicit
  opt-in (default off); with opt-in off the tracker does not hold
  the title at all, the stored column stays `NULL`, and the
  `activity.session.ended` payload has no `title` key.
- Stored sessions are purged after 30 days by retention helpers on
  the store.
- No native foreground-app source is implemented yet. The fallback
  source returns no app and an explicit degraded label: headless
  sessions expose no foreground app, and Wayland compositors do not
  let arbitrary clients enumerate other windows, so claiming an app
  would be fabrication. Activity tracking stays inactive until a
  real per-desktop source is wired in.

## Doctor

- `veytron doctor` prints JSON with OS, architecture and the
  measured `SandboxReport`. On Linux the report comes from running
  the helper in probe mode (apply to itself, print report, exit
  without executing anything); on other platforms it states plainly
  that confinement is unavailable and third-party providers are
  refused.
