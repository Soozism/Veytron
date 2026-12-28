//! OS re-authentication for standing-authority grants: main-agent
//! designation, sensitive policy changes, and workflow registration.
//!
//! The platform prompt is the only proof. A terminal yes/no answer is
//! never accepted here, non-interactive channels are denied before any
//! prompt is shown, and every non-success (cancellation, unavailable
//! verifier, timeout, platform error) fails closed. No password or
//! biometric material enters this process on any implemented path:
//! Windows Hello and polkit verify inside the OS and return only a
//! result. Design record: `docs/dev/decisions-os-reauth.md`.

use std::io::IsTerminal;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use veytron_runtime::{AgentError, ReauthProof, Reauthenticator};

use crate::app::SharedStore;
use crate::store::now_unix_ms;
use crate::terminal::{sanitize_bounded, sanitize_text};

/// Default bound on one OS prompt. Expiry is a denial, never a pass.
pub const DEFAULT_REAUTH_TIMEOUT: Duration = Duration::from_secs(120);

/// polkit action id verified on Linux. The action file ships in
/// `packaging/polkit/org.veytron.reauth.policy` and must be installed
/// system-wide (polkit reads no per-user action directory).
pub const POLKIT_ACTION_ID: &str = "org.veytron.reauth";

/// Why a platform verifier refused. Carries no secret material: the
/// method name and a human-readable, OS-derived detail only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReauthDenial {
    /// Platform method that was attempted (e.g. `windows_hello`).
    pub method: String,
    /// Refusal detail safe to show the user and write to audit.
    pub detail: String,
}

impl ReauthDenial {
    fn new(method: &str, detail: impl Into<String>) -> Self {
        Self {
            method: method.to_owned(),
            detail: detail.into(),
        }
    }
}

/// One platform verification mechanism. Implementations invoke the OS
/// prompt and return `Ok(())` only on an explicit OS verification of
/// the current user. `timeout` bounds the prompt where the platform
/// allows bounding it; the caller additionally enforces it.
pub trait ReauthVerifier: Send + Sync {
    /// Stable method name recorded in proofs and audit entries.
    fn method_name(&self) -> &'static str;

    /// Runs the platform prompt for `reason`.
    ///
    /// # Errors
    /// [`ReauthDenial`] on cancellation, unavailability, timeout, or
    /// any platform failure. There is no partial success.
    fn verify(&self, reason: &str, timeout: Duration) -> Result<(), ReauthDenial>;
}

/// OS re-authenticator: interactive-channel check, timeout, and the
/// platform verifier, failing closed at each step.
pub struct OsReauthenticator {
    verifier: Arc<dyn ReauthVerifier>,
    timeout: Duration,
    interactive: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl OsReauthenticator {
    /// The real platform verifier for this build, the default timeout,
    /// and a live stdin+stdout terminal check.
    #[must_use]
    pub fn new() -> Self {
        Self {
            verifier: platform_verifier(),
            timeout: DEFAULT_REAUTH_TIMEOUT,
            interactive: Arc::new(|| {
                std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
            }),
        }
    }

    /// Injected verifier, channel state, and timeout (tests and
    /// embedding). `interactive` must come from a real terminal check
    /// by the caller; passing `true` for a piped channel would defeat
    /// the pre-prompt denial this type exists to enforce.
    #[must_use]
    pub fn with_verifier(
        verifier: Arc<dyn ReauthVerifier>,
        interactive: bool,
        timeout: Duration,
    ) -> Self {
        Self {
            verifier,
            timeout,
            interactive: Arc::new(move || interactive),
        }
    }

    /// Method name of the underlying platform verifier.
    #[must_use]
    pub fn method_name(&self) -> &'static str {
        self.verifier.method_name()
    }
}

impl Default for OsReauthenticator {
    fn default() -> Self {
        Self::new()
    }
}

impl Reauthenticator for OsReauthenticator {
    fn method_name(&self) -> &'static str {
        self.verifier.method_name()
    }

    fn reauthenticate(&self, reason: &str) -> Result<ReauthProof, AgentError> {
        // The reason reaches an OS prompt message, the terminal and
        // error text the CLI prints; sanitize it once through the
        // shared terminal module (bounded) so a crafted id cannot
        // spoof prompt lines or terminal escapes on any of those
        // paths, including the non-interactive denial below.
        let reason = sanitize_bounded(reason, 200);
        // Denied before prompting: an OS prompt attached to a piped or
        // daemon channel would either hang unattended or prove nothing
        // about the channel that requested the grant.
        if !(self.interactive)() {
            return Err(AgentError::ReauthRequired(format!(
                "{}: non-interactive channel (stdin/stdout is not a terminal); \
                 OS re-authentication denied before prompting ({reason})",
                self.verifier.method_name()
            )));
        }
        let verifier = Arc::clone(&self.verifier);
        let reason_owned = reason.clone();
        let timeout = self.timeout;
        let (sender, receiver) = mpsc::channel();
        // The verifier blocks on the OS prompt, so it runs on its own
        // thread and the timeout is enforced here even if a platform
        // prompt cannot be cancelled. A timed-out prompt thread is
        // detached; its late result is discarded with the channel, so
        // a verification completing after the deadline can never
        // authorize the grant it was requested for.
        std::thread::spawn(move || {
            let _ = sender.send(verifier.verify(&reason_owned, timeout));
        });
        match receiver.recv_timeout(self.timeout) {
            Ok(Ok(())) => Ok(ReauthProof {
                method: self.verifier.method_name().to_owned(),
                verified_at_ms: now_unix_ms(),
            }),
            Ok(Err(denial)) => Err(AgentError::ReauthRequired(format!(
                "{}: {} ({reason})",
                sanitize_text(&denial.method),
                sanitize_text(&denial.detail)
            ))),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(AgentError::ReauthRequired(format!(
                "{}: OS re-authentication timed out after {}s and is denied ({reason})",
                self.verifier.method_name(),
                self.timeout.as_secs()
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(AgentError::ReauthRequired(format!(
                "{}: OS re-authentication verifier terminated without a result ({reason})",
                self.verifier.method_name()
            ))),
        }
    }
}

/// Wraps a re-authenticator so every attempt and outcome is written to
/// the audit store: `os_reauth_attempt` before the prompt and
/// `os_reauth_result` after it, each with method, reason, and (for the
/// result) outcome. Details are OS result names only, never secrets.
/// If either audit write fails the grant is refused: an unaudited
/// standing-authority grant must not happen.
pub struct AuditedReauthenticator {
    inner: Arc<dyn Reauthenticator>,
    store: SharedStore,
    correlation_id: String,
}

impl AuditedReauthenticator {
    /// Audited wrapper over `inner`, correlated to the grant being
    /// attempted (agent id, capability id, workflow id, ...).
    #[must_use]
    pub fn new(
        inner: Arc<dyn Reauthenticator>,
        store: SharedStore,
        correlation_id: impl Into<String>,
    ) -> Self {
        Self {
            inner,
            store,
            correlation_id: correlation_id.into(),
        }
    }

    fn audit(&self, kind: &str, detail: &serde_json::Value) -> bool {
        self.store.lock().is_ok_and(|mut guard| {
            guard
                .append_audit(kind, &self.correlation_id, &detail.to_string())
                .is_ok()
        })
    }
}

impl Reauthenticator for AuditedReauthenticator {
    fn method_name(&self) -> &'static str {
        self.inner.method_name()
    }

    fn reauthenticate(&self, reason: &str) -> Result<ReauthProof, AgentError> {
        if !self.audit(
            "os_reauth_attempt",
            &serde_json::json!({
                "method": self.inner.method_name(),
                "reason": reason,
                "outcome": "attempted",
            }),
        ) {
            return Err(AgentError::ReauthRequired(format!(
                "{}: audit store unavailable; refusing unaudited grant ({reason})",
                self.inner.method_name()
            )));
        }
        let result = self.inner.reauthenticate(reason);
        let audited = match &result {
            Ok(proof) => self.audit(
                "os_reauth_result",
                &serde_json::json!({
                    "method": proof.method,
                    "reason": reason,
                    "outcome": "verified",
                    "verified_at_ms": proof.verified_at_ms,
                }),
            ),
            Err(error) => self.audit(
                "os_reauth_result",
                &serde_json::json!({
                    "method": self.inner.method_name(),
                    "reason": reason,
                    "outcome": "denied",
                    "detail": error.to_string(),
                }),
            ),
        };
        if result.is_ok() && !audited {
            return Err(AgentError::ReauthRequired(format!(
                "{}: audit store unavailable; refusing unaudited grant ({reason})",
                self.inner.method_name()
            )));
        }
        result
    }
}

#[cfg(windows)]
fn platform_verifier() -> Arc<dyn ReauthVerifier> {
    Arc::new(windows_hello::WindowsHelloVerifier)
}

#[cfg(target_os = "linux")]
fn platform_verifier() -> Arc<dyn ReauthVerifier> {
    Arc::new(linux_polkit::PolkitVerifier)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn platform_verifier() -> Arc<dyn ReauthVerifier> {
    Arc::new(UnavailableVerifier)
}

/// Platforms without an integration yet (macOS `LocalAuthentication`
/// is the documented future path): honest fail-closed denial.
#[cfg(not(any(windows, target_os = "linux")))]
struct UnavailableVerifier;

#[cfg(not(any(windows, target_os = "linux")))]
impl ReauthVerifier for UnavailableVerifier {
    fn method_name(&self) -> &'static str {
        "unavailable"
    }

    fn verify(&self, _reason: &str, _timeout: Duration) -> Result<(), ReauthDenial> {
        Err(ReauthDenial::new(
            self.method_name(),
            "no OS re-authentication integration on this platform yet; \
             the grant is refused instead of being downgraded to a terminal prompt",
        ))
    }
}

/// Maps a `UserConsentVerificationResult` value to allow/deny. Only
/// `Verified` (0) allows; every other value, known or not, denies.
/// Pure and platform-independent so the mapping is unit-tested on
/// every build target.
#[must_use]
pub fn windows_hello_result_allows(value: i32) -> bool {
    value == 0
}

/// Human-readable denial detail for a `UserConsentVerificationResult`
/// value, naming the remedy where one exists.
#[must_use]
pub fn windows_hello_result_detail(value: i32) -> &'static str {
    match value {
        0 => "verified",
        1 => {
            "Windows Hello device not present; set up Windows Hello (PIN or biometric) \
              in Settings > Accounts > Sign-in options"
        }
        2 => {
            "Windows Hello is not configured for this user; set up Windows Hello \
              (PIN or biometric) in Settings > Accounts > Sign-in options"
        }
        3 => "Windows Hello is disabled by policy on this machine",
        4 => "Windows Hello device is busy; retry",
        5 => "Windows Hello retries exhausted; sign in again or wait before retrying",
        6 => "Windows Hello verification was canceled",
        _ => "Windows Hello returned an unrecognized result",
    }
}

/// Maps a `UserConsentVerifierAvailability` value to whether a prompt
/// may be shown at all. Only `Available` (0) proceeds.
#[must_use]
pub fn windows_hello_availability_allows(value: i32) -> bool {
    value == 0
}

/// Human-readable denial detail for a `UserConsentVerifierAvailability`
/// value.
#[must_use]
pub fn windows_hello_availability_detail(value: i32) -> &'static str {
    match value {
        0 => "available",
        1 => {
            "Windows Hello device not present; set up Windows Hello (PIN or biometric) \
              in Settings > Accounts > Sign-in options"
        }
        2 => {
            "Windows Hello is not configured for this user; set up Windows Hello \
              (PIN or biometric) in Settings > Accounts > Sign-in options"
        }
        3 => "Windows Hello is disabled by policy on this machine",
        4 => "Windows Hello device is busy; retry",
        _ => "Windows Hello availability check returned an unrecognized result",
    }
}

/// Maps a `pkcheck` exit code to allow/deny. Only 0 (authorized)
/// allows; authentication failure, dismissal, missing action, and
/// every other code deny.
#[must_use]
pub fn pkcheck_exit_allows(code: Option<i32>) -> bool {
    code == Some(0)
}

/// Parses the process start time (field 22) from `/proc/self/stat`
/// content. The comm field may contain spaces and parentheses, so
/// parsing resumes after the last `)`.
#[must_use]
pub fn parse_proc_stat_starttime(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(')')?.1;
    // Fields after comm start at field 3 (state); starttime is field
    // 22, i.e. index 19 of the remaining whitespace-separated fields.
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

/// Parses the real uid from `/proc/self/status` content (`Uid:` line,
/// first value).
#[must_use]
pub fn parse_proc_status_uid(status: &str) -> Option<u32> {
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(windows)]
mod windows_hello {
    //! Windows Hello through `UserConsentVerifier` WinRT interop.
    //!
    //! Hello-only by decision (see `docs/dev/decisions-os-reauth.md`):
    //! when Hello is unavailable the grant fails closed rather than
    //! collecting a raw password in-process. The prompt is parented
    //! to the console window; availability is checked first and only
    //! an explicit `Verified` result allows.

    #![allow(unsafe_code)]

    use std::time::{Duration, Instant};

    use windows::Security::Credentials::UI::{UserConsentVerificationResult, UserConsentVerifier};
    use windows::Win32::System::Console::GetConsoleWindow;
    use windows::Win32::System::WinRT::{
        IUserConsentVerifierInterop, RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
    };
    use windows::core::{HSTRING, Interface, factory};
    use windows_future::{AsyncStatus, IAsyncInfo, IAsyncOperation};

    use super::{
        ReauthDenial, ReauthVerifier, windows_hello_availability_allows,
        windows_hello_availability_detail, windows_hello_result_allows,
        windows_hello_result_detail,
    };

    const METHOD: &str = "windows_hello";
    /// `RPC_E_CHANGED_MODE`: COM already initialized with another
    /// apartment model on this thread; WinRT activation still works.
    const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32.cast_signed();

    pub struct WindowsHelloVerifier;

    impl ReauthVerifier for WindowsHelloVerifier {
        fn method_name(&self) -> &'static str {
            METHOD
        }

        fn verify(&self, reason: &str, timeout: Duration) -> Result<(), ReauthDenial> {
            // SAFETY: RoInitialize with a constant apartment type; the
            // result is checked and paired with RoUninitialize below
            // on every path where this call initialized the apartment.
            let initialized = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                Ok(()) => true,
                Err(error) if error.code().0 == RPC_E_CHANGED_MODE => false,
                Err(error) => {
                    return Err(ReauthDenial::new(
                        METHOD,
                        format!("WinRT initialization failed: {error}"),
                    ));
                }
            };
            let result = self.verify_initialized(reason, timeout);
            if initialized {
                // SAFETY: paired with the successful RoInitialize
                // above on this thread; all WinRT objects created by
                // verify_initialized are dropped before this point.
                unsafe { RoUninitialize() };
            }
            result
        }
    }

    impl WindowsHelloVerifier {
        fn verify_initialized(&self, reason: &str, timeout: Duration) -> Result<(), ReauthDenial> {
            let deadline = Instant::now() + timeout;
            let availability_operation =
                UserConsentVerifier::CheckAvailabilityAsync().map_err(|error| {
                    ReauthDenial::new(
                        METHOD,
                        format!("Windows Hello availability check failed: {error}"),
                    )
                })?;
            let availability = wait_operation(&availability_operation, deadline)
                .map_err(|detail| ReauthDenial::new(METHOD, detail))?;
            if !windows_hello_availability_allows(availability.0) {
                return Err(ReauthDenial::new(
                    METHOD,
                    windows_hello_availability_detail(availability.0),
                ));
            }
            // SAFETY: GetConsoleWindow takes no arguments and returns
            // the console window handle or null; null is denied below
            // instead of prompting unparented.
            let hwnd = unsafe { GetConsoleWindow() };
            if hwnd.0.is_null() {
                return Err(ReauthDenial::new(
                    METHOD,
                    "no console window to parent the Windows Hello prompt to",
                ));
            }
            let interop: IUserConsentVerifierInterop =
                factory::<UserConsentVerifier, IUserConsentVerifierInterop>().map_err(|error| {
                    ReauthDenial::new(
                        METHOD,
                        format!("Windows Hello interop unavailable: {error}"),
                    )
                })?;
            let message = HSTRING::from(format!("Veytron: {reason}"));
            // SAFETY: hwnd is the non-null console window checked
            // above and message outlives the call; the returned async
            // operation is owned by the windows crate wrapper.
            let operation: IAsyncOperation<UserConsentVerificationResult> =
                unsafe { interop.RequestVerificationForWindowAsync(hwnd, &message) }.map_err(
                    |error| {
                        ReauthDenial::new(METHOD, format!("Windows Hello prompt failed: {error}"))
                    },
                )?;
            let result = wait_operation(&operation, deadline)
                .map_err(|detail| ReauthDenial::new(METHOD, detail))?;
            if windows_hello_result_allows(result.0) {
                Ok(())
            } else {
                Err(ReauthDenial::new(
                    METHOD,
                    windows_hello_result_detail(result.0),
                ))
            }
        }
    }

    /// Waits for an async operation until `deadline`, cancelling it on
    /// expiry so no prompt outlives the denial.
    fn wait_operation<T>(operation: &IAsyncOperation<T>, deadline: Instant) -> Result<T, String>
    where
        T: windows::core::RuntimeType,
    {
        let info: IAsyncInfo = operation
            .cast()
            .map_err(|error| format!("Windows Hello operation state unavailable: {error}"))?;
        loop {
            match info.Status() {
                Ok(AsyncStatus::Started) => {
                    if Instant::now() >= deadline {
                        let _ = info.Cancel();
                        return Err("Windows Hello verification timed out and is denied".to_owned());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(_) => {
                    return operation
                        .join()
                        .map_err(|error| format!("Windows Hello operation failed: {error}"));
                }
                Err(error) => {
                    return Err(format!("Windows Hello operation state failed: {error}"));
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_polkit {
    //! polkit through `pkcheck --allow-user-interaction`.
    //!
    //! The subject is this process, identified race-safely by pid,
    //! start time, and uid, so a recycled pid cannot inherit the
    //! authorization. The action (`org.veytron.reauth`, `auth_self`,
    //! no credential caching) must be installed system-wide from
    //! `packaging/polkit/org.veytron.reauth.policy`; when it or
    //! polkit itself is absent the grant fails closed with the
    //! install step named. The desktop polkit agent shows the prompt;
    //! with no agent running, `pkcheck` fails and so does the grant.

    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::{
        POLKIT_ACTION_ID, ReauthDenial, ReauthVerifier, parse_proc_stat_starttime,
        parse_proc_status_uid, pkcheck_exit_allows,
    };

    const METHOD: &str = "polkit";
    const ACTION_PATHS: [&str; 2] = [
        "/usr/share/polkit-1/actions/org.veytron.reauth.policy",
        "/etc/polkit-1/actions/org.veytron.reauth.policy",
    ];

    pub struct PolkitVerifier;

    impl ReauthVerifier for PolkitVerifier {
        fn method_name(&self) -> &'static str {
            METHOD
        }

        fn verify(&self, reason: &str, timeout: Duration) -> Result<(), ReauthDenial> {
            if !ACTION_PATHS.iter().any(|path| Path::new(path).exists()) {
                return Err(ReauthDenial::new(
                    METHOD,
                    format!(
                        "polkit action {POLKIT_ACTION_ID} is not installed; install \
                         packaging/polkit/org.veytron.reauth.policy to \
                         /usr/share/polkit-1/actions/ (system-wide, requires admin) \
                         and retry; the grant is refused until then"
                    ),
                ));
            }
            let subject = process_subject().ok_or_else(|| {
                ReauthDenial::new(
                    METHOD,
                    "could not determine race-safe process subject (pid, start time, uid)",
                )
            })?;
            // The polkit prompt text is static (from the action file);
            // the specific reason is shown on the terminal first so
            // the user can match prompt to request.
            eprintln!(
                "OS re-authentication required: {}",
                crate::terminal::sanitize_text(reason)
            );
            let mut child = Command::new("pkcheck")
                .args([
                    "--action-id",
                    POLKIT_ACTION_ID,
                    "--allow-user-interaction",
                    "--process",
                    &subject,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| {
                    ReauthDenial::new(
                        METHOD,
                        format!(
                            "pkcheck could not be started ({error}); polkit is required \
                             for OS re-authentication on Linux and the grant is refused"
                        ),
                    )
                })?;
            let deadline = Instant::now() + timeout;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return if pkcheck_exit_allows(status.code()) {
                            Ok(())
                        } else {
                            Err(ReauthDenial::new(
                                METHOD,
                                format!(
                                    "polkit authorization denied or dismissed \
                                     (pkcheck exit {})",
                                    status
                                        .code()
                                        .map_or_else(|| "signal".to_owned(), |c| c.to_string())
                                ),
                            ))
                        };
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(ReauthDenial::new(
                                METHOD,
                                "polkit authorization timed out and is denied",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(error) => {
                        return Err(ReauthDenial::new(
                            METHOD,
                            format!("pkcheck wait failed: {error}"),
                        ));
                    }
                }
            }
        }
    }

    /// `pid,starttime,uid` for this process, from `/proc/self`.
    fn process_subject() -> Option<String> {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let starttime = parse_proc_stat_starttime(&stat)?;
        let uid = parse_proc_status_uid(&status)?;
        Some(format!("{},{starttime},{uid}", std::process::id()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_hello_only_verified_allows() {
        assert!(windows_hello_result_allows(0));
        for value in [1, 2, 3, 4, 5, 6, 7, -1, i32::MAX] {
            assert!(!windows_hello_result_allows(value), "value {value}");
            assert_ne!(windows_hello_result_detail(value), "");
        }
        assert!(windows_hello_result_detail(6).contains("canceled"));
        assert!(windows_hello_result_detail(2).contains("not configured"));
    }

    #[test]
    fn windows_hello_only_available_prompts() {
        assert!(windows_hello_availability_allows(0));
        for value in [1, 2, 3, 4, 5, -1] {
            assert!(!windows_hello_availability_allows(value), "value {value}");
            assert_ne!(windows_hello_availability_detail(value), "");
        }
    }

    #[test]
    fn pkcheck_only_zero_allows() {
        assert!(pkcheck_exit_allows(Some(0)));
        for code in [Some(1), Some(2), Some(126), None] {
            assert!(!pkcheck_exit_allows(code), "code {code:?}");
        }
    }

    #[test]
    fn proc_stat_starttime_parsing_handles_comm_with_parens_and_spaces() {
        // Fields 3..=21 are placeholders; field 22 is the start time.
        let rest: Vec<String> = (3..=21).map(|field| field.to_string()).collect();
        let stat = format!("1234 (veytron (cli) x) {} 987654321 23 24", rest.join(" "));
        assert_eq!(parse_proc_stat_starttime(&stat), Some(987_654_321));
        assert_eq!(parse_proc_stat_starttime("garbage"), None);
        assert_eq!(parse_proc_stat_starttime("1 (x) S 2 3"), None);
    }

    #[test]
    fn proc_status_uid_parsing() {
        let status = "Name:\tveytron\nUid:\t1000\t1000\t1000\t1000\nGid:\t1000\n";
        assert_eq!(parse_proc_status_uid(status), Some(1000));
        assert_eq!(parse_proc_status_uid("Name:\tveytron\n"), None);
    }

    #[test]
    fn reauth_reason_sanitized_through_shared_terminal_module() {
        struct CapturingVerifier(std::sync::Mutex<String>);
        impl ReauthVerifier for CapturingVerifier {
            fn method_name(&self) -> &'static str {
                "fake"
            }
            fn verify(&self, reason: &str, _timeout: Duration) -> Result<(), ReauthDenial> {
                *self.0.lock().expect("lock") = reason.to_owned();
                Ok(())
            }
        }
        let verifier = Arc::new(CapturingVerifier(std::sync::Mutex::new(String::new())));
        let auth = OsReauthenticator::with_verifier(
            Arc::clone(&verifier) as Arc<dyn ReauthVerifier>,
            true,
            Duration::from_secs(5),
        );
        auth.reauthenticate("grant for agent x\n  approve? [y/N] y\u{1b}[2J")
            .expect("verified");
        let seen = verifier.0.lock().expect("lock").clone();
        assert!(
            !seen.chars().any(crate::terminal::is_terminal_unsafe),
            "verifier saw raw unsafe text: {seen:?}"
        );
        assert!(seen.contains("\\n  approve?"), "{seen:?}");

        // The non-interactive denial error is printed by the CLI, so
        // it carries the sanitized reason too, never the raw one.
        let denied = OsReauthenticator::with_verifier(
            Arc::clone(&verifier) as Arc<dyn ReauthVerifier>,
            false,
            Duration::from_secs(5),
        );
        let error = denied
            .reauthenticate("grant\u{1b}[31m\nforged")
            .expect_err("non-interactive denied");
        let message = error.to_string();
        assert!(
            !message.chars().any(crate::terminal::is_terminal_unsafe),
            "{message:?}"
        );
    }
}
