//! Secret entry without terminal echo (docs/07-product/ui-and-cli.md:
//! key entry only via a secure prompt; docs/05-data/config-and-secrets.md:
//! secrets only in the OS keychain).
//!
//! Echo is disabled for exactly one line read and restored on every
//! exit path via RAII. Where echo cannot be disabled the read is
//! refused (fail closed) rather than echoing the secret. Sensitive
//! stdin input is likewise refused on a terminal, where it would
//! echo: pipe it or use a file instead. Secret buffers are
//! overwritten before drop (best effort without a zeroize
//! dependency: the allocation is filled and fenced so the writes
//! are not elided; copies made by callers remain their duty).

use std::io::{IsTerminal, Read, Write};

/// RAII guard restoring terminal echo on drop.
struct EchoGuard {
    restore: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        if let Some(restore) = self.restore.take() {
            restore();
        }
    }
}

#[cfg(unix)]
fn disable_echo() -> std::io::Result<EchoGuard> {
    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    use std::os::fd::AsFd;

    let stdin = std::io::stdin();
    let fd = stdin.as_fd();
    let original = tcgetattr(fd).map_err(std::io::Error::from)?;
    let mut quiet = original.clone();
    quiet.local_flags.remove(LocalFlags::ECHO);
    tcsetattr(fd, SetArg::TCSANOW, &quiet).map_err(std::io::Error::from)?;
    Ok(EchoGuard {
        restore: Some(Box::new(move || {
            let _ = tcsetattr(std::io::stdin().as_fd(), SetArg::TCSANOW, &original);
        })),
    })
}

#[cfg(windows)]
fn disable_echo() -> std::io::Result<EchoGuard> {
    #![allow(unsafe_code)]
    use windows::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };

    // SAFETY: standard console handle queries; mode is restored by
    // the guard on every exit path.
    unsafe {
        let handle = GetStdHandle(STD_INPUT_HANDLE)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let mut original = CONSOLE_MODE(0);
        GetConsoleMode(handle, &mut original)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let quiet = CONSOLE_MODE(original.0 & !ENABLE_ECHO_INPUT.0);
        SetConsoleMode(handle, quiet).map_err(|error| std::io::Error::other(error.to_string()))?;
        Ok(EchoGuard {
            restore: Some(Box::new(move || {
                if let Ok(handle) = GetStdHandle(STD_INPUT_HANDLE) {
                    let _ = SetConsoleMode(handle, original);
                }
            })),
        })
    }
}

#[cfg(not(any(unix, windows)))]
fn disable_echo() -> std::io::Result<EchoGuard> {
    Err(std::io::Error::other(
        "terminal echo cannot be disabled on this platform; refusing secret entry",
    ))
}

/// Overwrites a buffer before it is dropped. `black_box` plus a
/// compiler fence keep the fill from being optimized away as a dead
/// store; this is the std-only equivalent of a zeroize crate for
/// the buffers this module owns.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes.as_mut_ptr());
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// [`zeroize_bytes`] for a string buffer, reusing its allocation.
pub fn zeroize_string(text: &mut String) {
    let mut bytes = std::mem::take(text).into_bytes();
    zeroize_bytes(&mut bytes);
}

/// A secret read from the terminal. The buffer is overwritten on
/// drop and `Debug` never shows the value; callers should pass
/// [`SecretString::as_str`] onward without cloning it into a plain
/// `String` that would outlive the overwrite.
pub struct SecretString(String);

impl SecretString {
    /// The secret text, for the one consumer that stores it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString([redacted])")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

/// Reads one secret line from the terminal with echo disabled.
/// Echo is disabled *before* the prompt is printed, so keystrokes
/// typed ahead while the prompt appears are never echoed. The
/// prompt is written to stderr; a newline is echoed after entry so
/// the shell prompt starts on a fresh line. The returned value is
/// trimmed of the trailing newline only and zeroized on drop.
///
/// # Errors
/// When stdin is not a terminal, echo cannot be disabled, or the
/// read fails. Never falls back to echoed input.
pub fn read_secret_line(prompt: &str) -> std::io::Result<SecretString> {
    if !std::io::stdin().is_terminal() {
        return Err(std::io::Error::other(
            "secret entry requires an interactive terminal",
        ));
    }
    let guard = disable_echo()?;
    let mut stderr = std::io::stderr();
    let prompted = write!(stderr, "{prompt}").and_then(|()| stderr.flush());
    let mut line = String::new();
    let result = prompted.and_then(|()| std::io::stdin().read_line(&mut line));
    drop(guard);
    let _ = writeln!(stderr);
    if let Err(error) = result {
        zeroize_string(&mut line);
        return Err(error);
    }
    let keep = line.trim_end_matches(['\r', '\n']).len();
    line.truncate(keep);
    Ok(SecretString(line))
}

/// Sensitive stdin is only for pipes and redirects: on a terminal
/// the input would be echoed to the screen (and scrollback), so it
/// is refused with the safe alternatives named.
fn ensure_stdin_not_terminal(is_terminal: bool, label: &str) -> std::io::Result<()> {
    if is_terminal {
        return Err(std::io::Error::other(format!(
            "--{label}-stdin on a terminal would echo the input; \
             pipe it instead (printf %s '...' | veytron ... --{label}-stdin) \
             or use --{label}-file"
        )));
    }
    Ok(())
}

/// Reads sensitive text input from a file or stdin, never argv
/// (shell history and process listings must not carry it).
///
/// # Errors
/// When neither or both sources are given, or the read fails.
pub fn read_sensitive_text(
    file: Option<&std::path::Path>,
    from_stdin: bool,
    label: &str,
) -> std::io::Result<String> {
    match (file, from_stdin) {
        (Some(path), false) => std::fs::read_to_string(path),
        (None, true) => {
            ensure_stdin_not_terminal(std::io::stdin().is_terminal(), label)?;
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            Ok(text)
        }
        (None, false) => Err(std::io::Error::other(format!(
            "{label} must come from --{label}-file or --{label}-stdin, never the command line"
        ))),
        (Some(_), true) => Err(std::io::Error::other(format!(
            "give only one of --{label}-file and --{label}-stdin"
        ))),
    }
}

/// Reads sensitive JSON input from a file or stdin; absent both,
/// returns an empty object (the previous `--input {}` default).
///
/// # Errors
/// When both sources are given, the read fails, or JSON is invalid.
pub fn read_sensitive_json(
    file: Option<&std::path::Path>,
    from_stdin: bool,
) -> Result<serde_json::Value, String> {
    if file.is_none() && !from_stdin {
        return Ok(serde_json::json!({}));
    }
    let mut text = read_sensitive_text(file, from_stdin, "input").map_err(|e| e.to_string())?;
    let parsed = serde_json::from_str(&text).map_err(|e| format!("invalid JSON input: {e}"));
    // The raw text may carry secrets the parsed value also holds;
    // do not leave a second copy in freed memory.
    zeroize_string(&mut text);
    parsed
}

#[cfg(test)]
mod tests {
    use super::{SecretString, ensure_stdin_not_terminal, zeroize_bytes, zeroize_string};

    #[test]
    fn secret_stdin_on_terminal_refused_with_safe_alternative() {
        let error = ensure_stdin_not_terminal(true, "task").expect_err("tty stdin refused");
        let message = error.to_string();
        assert!(message.contains("echo"), "{message}");
        assert!(message.contains("--task-file"), "{message}");
        assert!(message.contains("pipe"), "{message}");
        assert!(
            ensure_stdin_not_terminal(false, "task").is_ok(),
            "piped stdin allowed"
        );
    }

    #[test]
    fn secret_buffers_are_overwritten_before_drop() {
        let mut bytes = b"hunter2".to_vec();
        zeroize_bytes(&mut bytes);
        assert!(bytes.iter().all(|byte| *byte == 0), "{bytes:?}");
        let mut text = "hunter2".to_owned();
        zeroize_string(&mut text);
        assert_eq!(text, "");
        let secret = SecretString("hunter2".to_owned());
        assert_eq!(secret.as_str(), "hunter2");
        assert_eq!(format!("{secret:?}"), "SecretString([redacted])");
    }
}
