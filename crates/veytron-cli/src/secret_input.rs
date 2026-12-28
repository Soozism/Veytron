//! Secret entry without terminal echo (docs/07-product/ui-and-cli.md:
//! key entry only via a secure prompt; docs/05-data/config-and-secrets.md:
//! secrets only in the OS keychain).
//!
//! Echo is disabled for exactly one line read and restored on every
//! exit path via RAII. Where echo cannot be disabled the read is
//! refused (fail closed) rather than echoing the secret.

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

/// Reads one secret line from the terminal with echo disabled.
/// The prompt is written to stderr; a newline is echoed after entry
/// so the shell prompt starts on a fresh line. The returned value is
/// trimmed of the trailing newline only.
///
/// # Errors
/// When stdin is not a terminal, echo cannot be disabled, or the
/// read fails. Never falls back to echoed input.
pub fn read_secret_line(prompt: &str) -> std::io::Result<String> {
    if !std::io::stdin().is_terminal() {
        return Err(std::io::Error::other(
            "secret entry requires an interactive terminal",
        ));
    }
    let mut stderr = std::io::stderr();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;
    let guard = disable_echo()?;
    let mut line = String::new();
    let result = std::io::stdin().read_line(&mut line);
    drop(guard);
    let _ = writeln!(stderr);
    result?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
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
    let text = read_sensitive_text(file, from_stdin, "input").map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| format!("invalid JSON input: {e}"))
}
