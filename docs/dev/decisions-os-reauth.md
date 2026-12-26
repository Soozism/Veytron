# Decisions: OS re-authentication

Scope: proving user presence to the OS before standing-authority
grants — main-agent designation, sensitive policy changes, and
workflow registration (including draft approval). Implementation:
`crates/veytron-cli/src/reauth.rs` (`OsReauthenticator`), wired in
`agent_host.rs`, `app.rs` (`policy_set`), and `automation.rs`
(`register_workflow`, `approve_draft`).

## Library research

- `windows` 0.62 (already a workspace dependency for `AppContainer`
  confinement): the `Security_Credentials_UI` feature exposes
  `UserConsentVerifier::CheckAvailabilityAsync`, and
  `Win32_System_WinRT` exposes `IUserConsentVerifierInterop::
  RequestVerificationForWindowAsync`, the documented desktop interop
  path that parents the Hello prompt to a window handle. No new
  crate was needed for the prompt itself; three features were added
  to the existing dependency, plus a direct `windows-future` 0.3.2
  dependency (already transitive through `windows`) for the
  `IAsyncOperation`/`IAsyncInfo` types used to bound and cancel the
  prompt. The result/availability enums are plain `i32` wrappers,
  so the allow/deny mapping is a pure function unit-tested on every
  target.
- Linux needs no crate: polkit's own `pkcheck` client is the
  supported interface, and spawning it keeps the polkit agent, PAM
  stack, and credential handling entirely inside the OS. A D-Bus
  client crate would add a large dependency to re-implement what
  `pkcheck --allow-user-interaction` already does.
- No credential-handling crate (password prompts, zeroization) was
  adopted, by the Windows decision below: no implemented path ever
  holds a password in this process.

## Design decisions

- **Windows is Hello-only; unavailable Hello fails closed.** The
  alternative — `CredUIPromptForWindowsCredentialsW` plus
  `LogonUserW` verification — was rejected on security grounds:
  it puts the user's raw password in this process's memory
  (zeroization reduces but does not remove exposure to dumps,
  debuggers, and memory-disclosure bugs), trains users to type
  their Windows password into a console application's prompt
  (exactly the phishing pattern Hello exists to break), counts
  against account lockout, and behaves inconsistently for
  Microsoft-account, PIN-only, and domain accounts. Hello
  verification never exposes a secret to the application and the OS
  owns PIN/biometric policy. The cost is explicit: a machine with
  no Hello PIN or biometric configured cannot designate, widen
  policy, or register workflows until the user sets one up in
  Settings > Accounts > Sign-in options; the denial message says
  so. That is the intended fail-closed posture, not a downgrade to
  a terminal prompt.
- **Only `Verified` allows.** Availability is checked first
  (`CheckAvailabilityAsync`); only `Available` proceeds to
  `RequestVerificationForWindowAsync` with the console window
  handle (`GetConsoleWindow`) and a message naming the grant.
  `Canceled`, `DeviceBusy`, `RetriesExhausted`, `DeviceNotPresent`,
  `NotConfiguredForUser`, `DisabledByPolicy`, unknown values, and
  platform errors all deny, with the remedy named where one exists.
- **Linux uses polkit `auth_self`, never `auth_self_keep`.** The
  shipped action `packaging/polkit/org.veytron.reauth.policy`
  requires the requesting user to authenticate as themselves on
  every grant; credential caching would let a later grant ride on
  an earlier prompt. `pkcheck` is invoked with
  `--allow-user-interaction` and a race-safe process subject
  (`pid,starttime,uid` from `/proc/self`), so a recycled pid cannot
  inherit an authorization. Only exit code 0 allows. The action
  file must be installed system-wide (`/usr/share/polkit-1/actions/`)
  because polkit reads no per-user action directory; the `.deb`
  installs it, the per-user tarball ships it and the installer
  prints the exact admin command, and the verifier itself refuses
  with that install step named when the action is absent. With no
  desktop polkit agent running, `pkcheck` fails and the grant is
  refused. The polkit prompt text is static (from the action file),
  so the specific reason is printed to the terminal before invoking
  `pkcheck` for the user to match prompt to request.
- **macOS and other platforms fail closed.** No
  `LocalAuthentication` integration exists yet; the verifier denies
  with that stated plainly instead of substituting a terminal
  prompt. This is a known platform gap, recorded here rather than
  hidden.
- **Non-interactive channels are denied before prompting.** Both
  stdin and stdout must be terminals. An OS prompt attached to a
  piped or daemon channel would either hang unattended or prove
  nothing about the requesting channel. The verifier is not invoked
  at all in that case (asserted by counting fake in tests).
- **Timeout is a denial (120 s default).** The platform prompt runs
  on its own thread; on expiry the grant is refused and the late
  result is discarded, so a verification completing after the
  deadline can never authorize the grant it was requested for. The
  Windows operation is additionally cancelled (`IAsyncInfo::Cancel`)
  and the `pkcheck` child is killed, so no prompt outlives the
  denial where the platform allows cancelling it.
- **Sensitive policy changes are the widening ones.** `policy set`
  to `allow` or `ask` grants standing authority and requires OS
  re-authentication. Tightening to `deny` requires the interactive
  terminal and confirmation but no prompt: the user must always be
  able to lock a capability down, including on a machine where
  Hello/polkit is unavailable. Refusal persists nothing.
- **Workflow registration always prompts, after validation.** The
  definition is validated and its approved scope derived first, then
  re-authentication runs, then anything is persisted; refusal
  registers nothing. Draft approval is gated identically (draft
  known pending first; refusal leaves it pending), because approval
  grants the same unattended scope as direct registration.
- **Every attempt and result is audited.** `os_reauth_attempt`
  before the prompt and `os_reauth_result` after it, each with
  method, reason, and outcome, correlated to the grant target, in
  the existing hash-chained audit store. Grant paths additionally
  record `auth_method` on their own success entries. No secret
  material exists on these paths to audit; details are OS result
  names only.

## Known limits

- Windows behavior is type-checked against the Windows target where
  the toolchain allows but is **unverified on a real Windows
  machine** until exercised there: Hello prompt parenting to the
  console window (including under Windows Terminal), availability
  states, and cancellation must be confirmed manually. The manual
  test commands and expected prompt behavior belong in the delivery
  report for this change and should be run on the owner's PC.
- Adjacent grant paths are not yet re-auth gated: agent/model
  provider registration (which records `agent.run`/`llm.chat` policy
  grants) and MCP sampling allowance still rely on interactive
  terminal plus explicit confirmation. They are separate
  deliverables; this change does not claim them covered.
- A same-user attacker who can already run code in the user's
  interactive session can trigger a prompt and social-engineer the
  click; OS re-authentication proves user presence at grant time,
  it does not make a compromised session safe. The audit chain is
  the record that a grant happened.
- Linux without a polkit agent (headless/SSH-only sessions) cannot
  complete grants; that is fail-closed by design.
