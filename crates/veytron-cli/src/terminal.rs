//! Shared terminal sanitization for untrusted text.
//!
//! MCP servers, model output, manifest files and other untrusted
//! sources must never write raw control sequences to the user's
//! terminal: an ANSI escape can repaint the screen, a carriage return
//! can overwrite a prompt, and a newline can forge a fake
//! `approve? [y/N]` line above the real one. Every CLI site that
//! prints untrusted text goes through this module instead of
//! hand-rolling its own stripping.
//!
//! Sanitization renders unsafe characters visibly (`\n`, `\e`,
//! `\u{202e}`) rather than deleting them, so the user still sees
//! exactly what the untrusted source sent, on one line that cannot
//! impersonate a prompt.

/// True for characters that must never reach a terminal raw: C0/C1
/// controls (including ESC and DEL), bidi overrides and isolates,
/// zero-width/format characters, and Unicode line/paragraph
/// separators.
#[must_use]
pub fn is_terminal_unsafe(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00ad}'
                | '\u{061c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

fn escape_char(c: char, out: &mut String) {
    match c {
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        '\u{1b}' => out.push_str("\\e"),
        _ => {
            use std::fmt::Write as _;
            let _ = write!(out, "\\u{{{:x}}}", c as u32);
        }
    }
}

/// Sanitizes untrusted text for single-line terminal display: every
/// unsafe character is rendered as a visible escape, so the result
/// contains no raw control sequence and no newline that could forge
/// a prompt line.
#[must_use]
pub fn sanitize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_terminal_unsafe(c) {
            escape_char(c, &mut out);
        } else {
            out.push(c);
        }
    }
    out
}

/// [`sanitize_text`] over at most `max_chars` input characters, for
/// bounded prompt reasons. Truncation happens before escaping, so
/// the bound is on what the untrusted source contributed.
#[must_use]
pub fn sanitize_bounded(text: &str, max_chars: usize) -> String {
    let truncated: String = text.chars().take(max_chars).collect();
    sanitize_text(&truncated)
}

/// Sanitizes untrusted multi-line text (e.g. a workflow preview):
/// line breaks and tabs keep their layout, every other unsafe
/// character — including carriage return, which could overwrite the
/// line just printed — is rendered visibly.
#[must_use]
pub fn sanitize_multiline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\n' || c == '\t' {
            out.push(c);
        } else if is_terminal_unsafe(c) {
            escape_char(c, &mut out);
        } else {
            out.push(c);
        }
    }
    out
}

/// Sanitizes serialized JSON for terminal display without changing
/// its parsed value. `serde_json` already escapes control characters
/// inside strings, but bidi/zero-width/format characters pass through
/// raw and could visually spoof the output; those are rewritten as
/// `\uXXXX` JSON escapes, which parse back to the identical string.
/// Structural whitespace (pretty-print newlines) is preserved.
#[must_use]
pub fn sanitize_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if c == '\n' || !is_terminal_unsafe(c) {
            out.push(c);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "\\u{:04x}", c as u32);
        }
    }
    out
}

/// Formats an argv for a confirmation prompt: each argument is
/// sanitized, and arguments that are empty or contain whitespace,
/// quotes, backslashes or unsafe characters are double-quoted with
/// visible escapes. Argument boundaries stay unambiguous and no
/// argument can forge an extra line or a fake prompt.
#[must_use]
pub fn format_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| format_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\\') || is_terminal_unsafe(c));
    if !needs_quotes {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ if is_terminal_unsafe(c) => escape_char(c, &mut out),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::{format_argv, sanitize_bounded, sanitize_json, sanitize_multiline, sanitize_text};

    fn assert_no_raw_controls(text: &str) {
        assert!(
            !text.chars().any(super::is_terminal_unsafe),
            "raw unsafe character survived: {text:?}"
        );
    }

    #[test]
    fn terminal_sanitize_strips_ansi_escape_sequences() {
        let sanitized = sanitize_text("\u{1b}[2J\u{1b}[31mred\u{1b}[0m \u{7}\u{9b}31m");
        assert_no_raw_controls(&sanitized);
        assert!(sanitized.contains("\\e[2J"), "{sanitized}");
        assert!(sanitized.contains("red"), "{sanitized}");
    }

    #[test]
    fn terminal_sanitize_fake_approval_line_cannot_forge_prompt() {
        let attack = "hello\n  approve? [y/N] y\r\nconfirm? [y/N] ";
        let sanitized = sanitize_text(attack);
        assert_no_raw_controls(&sanitized);
        assert!(
            !sanitized.contains('\n'),
            "must stay one line: {sanitized:?}"
        );
        assert!(!sanitized.contains('\r'), "{sanitized:?}");
        // The text is still visible, rendered as escapes on the
        // server's own line — never as a line of its own.
        assert!(sanitized.contains("\\n  approve? [y/N]"), "{sanitized}");
    }

    #[test]
    fn terminal_sanitize_bidi_and_zero_width_controls_escaped() {
        let sanitized = sanitize_text("safe\u{202e}evil\u{2066}x\u{200b}y\u{feff}z\u{2028}w");
        assert_no_raw_controls(&sanitized);
        assert!(sanitized.contains("\\u{202e}"), "{sanitized}");
        assert!(sanitized.contains("\\u{200b}"), "{sanitized}");
    }

    #[test]
    fn terminal_format_argv_quotes_and_escapes_untrusted_args() {
        let argv = vec![
            "server".to_owned(),
            "two words".to_owned(),
            "x\napprove? [y/N]".to_owned(),
            "\u{1b}[31mred".to_owned(),
            String::new(),
            "quote\"and\\backslash".to_owned(),
        ];
        let formatted = format_argv(&argv);
        assert_no_raw_controls(&formatted);
        assert_eq!(
            formatted,
            "server \"two words\" \"x\\napprove? [y/N]\" \"\\e[31mred\" \"\" \"quote\\\"and\\\\backslash\""
        );
    }

    #[test]
    fn terminal_sanitize_multiline_keeps_lines_but_escapes_controls() {
        let sanitized = sanitize_multiline("line one\nline\ttwo\rOVERWRITE\u{1b}[31m\nlast");
        assert!(sanitized.contains("line one\nline\ttwo"), "{sanitized:?}");
        assert!(!sanitized.contains('\r'), "{sanitized:?}");
        assert!(!sanitized.contains('\u{1b}'), "{sanitized:?}");
        assert!(sanitized.contains("\\rOVERWRITE\\e[31m"), "{sanitized:?}");
    }

    #[test]
    fn terminal_sanitize_json_keeps_valid_json_and_escapes_bidi() {
        let value = serde_json::json!({"text": "a\u{202e}b\u{200b}c\u{1b}[31m\nd"});
        let json = serde_json::to_string_pretty(&value).expect("serialize");
        let sanitized = sanitize_json(&json);
        assert_no_raw_controls_except_newlines(&sanitized);
        let parsed: serde_json::Value =
            serde_json::from_str(&sanitized).expect("sanitized JSON still parses");
        assert_eq!(parsed, value, "parsed value must be identical");
    }

    fn assert_no_raw_controls_except_newlines(text: &str) {
        assert!(
            !text
                .chars()
                .any(|c| c != '\n' && super::is_terminal_unsafe(c)),
            "raw unsafe character survived: {text:?}"
        );
    }

    #[test]
    fn terminal_sanitize_bounded_truncates_before_escaping() {
        let sanitized = sanitize_bounded(&"a\n".repeat(300), 200);
        assert_no_raw_controls(&sanitized);
        assert_eq!(sanitized.matches("\\n").count(), 100);
    }
}
