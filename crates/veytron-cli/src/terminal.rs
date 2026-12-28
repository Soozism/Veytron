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
/// zero-width/format characters, Unicode line/paragraph separators,
/// tag characters, interlinear annotation anchors, and invisible
/// filler characters that render as blank space while carrying
/// hidden content.
#[must_use]
pub fn is_terminal_unsafe(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00ad}' // soft hyphen
                | '\u{034f}' // combining grapheme joiner
                | '\u{061c}' // arabic letter mark
                | '\u{115f}' // hangul choseong filler
                | '\u{1160}' // hangul jungseong filler
                | '\u{17b4}' // khmer inherent aq
                | '\u{17b5}' // khmer inherent aa
                | '\u{180e}' // mongolian vowel separator
                | '\u{200b}'..='\u{200f}' // zero-width + directional marks
                | '\u{2028}'..='\u{202e}' // line/paragraph sep, bidi embedding/override
                | '\u{2060}'..='\u{206f}' // word joiner, invisible operators,
                // bidi isolates, deprecated format characters
                | '\u{2800}' // braille pattern blank
                | '\u{3164}' // hangul filler
                | '\u{feff}' // BOM / zero-width no-break space
                | '\u{ffa0}' // halfwidth hangul filler
                | '\u{fff9}'..='\u{fffb}' // interlinear annotation anchors
                | '\u{e0001}' // language tag
                | '\u{e0020}'..='\u{e007f}' // tag characters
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
/// bounded prompt fields: an untrusted field must not flood the
/// terminal and push the real prompt off screen. Truncation happens
/// before escaping, so the bound is on what the untrusted source
/// contributed, and a visible marker records that it happened — a
/// truncated field is never presented as the complete value.
#[must_use]
pub fn sanitize_bounded(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return sanitize_text(text);
    }
    let truncated: String = text.chars().take(max_chars).collect();
    format!(
        "{}…[truncated {} chars]",
        sanitize_text(&truncated),
        total - max_chars
    )
}

/// Sanitizes a command-line parser error for display. Clap echoes
/// the offending argument, so a crafted argument containing a
/// newline or tab could otherwise forge a fake prompt/status line
/// inside the parser's own multi-line error. The whole rendered
/// error is collapsed to one bounded line with visible escapes;
/// help/version output is static text and does not go through here.
#[must_use]
pub fn sanitize_parser_error(rendered: &str) -> String {
    sanitize_bounded(rendered.trim_end(), 4096)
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
            // JSON `\uXXXX` is exactly four hex digits: astral
            // characters (tag characters) need a surrogate pair or
            // the output stops parsing back to the same value.
            use std::fmt::Write as _;
            let mut units = [0_u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// Most arguments a confirmation prompt renders; the rest are
/// counted in a visible marker instead of flooding the terminal.
const MAX_ARGV_SHOWN: usize = 64;
/// Most characters of one argument a confirmation prompt renders.
const MAX_ARG_CHARS: usize = 512;

/// Formats an argv for a confirmation prompt: each argument is
/// sanitized, and arguments that are empty or contain whitespace,
/// quotes, backslashes or unsafe characters are double-quoted with
/// visible escapes. Argument boundaries stay unambiguous and no
/// argument can forge an extra line or a fake prompt. Oversized
/// arguments and argument lists are truncated with a visible
/// marker, never silently: the user sees the display is partial
/// and can decline.
#[must_use]
pub fn format_argv(argv: &[String]) -> String {
    let mut parts: Vec<String> = argv
        .iter()
        .take(MAX_ARGV_SHOWN)
        .map(|arg| format_arg(arg))
        .collect();
    if argv.len() > MAX_ARGV_SHOWN {
        parts.push(format!("…[+{} more args]", argv.len() - MAX_ARGV_SHOWN));
    }
    parts.join(" ")
}

fn format_arg(arg: &str) -> String {
    let total = arg.chars().count();
    let truncated = total > MAX_ARG_CHARS;
    let shown: String = arg.chars().take(MAX_ARG_CHARS).collect();
    let needs_quotes = truncated
        || shown.is_empty()
        || shown
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\\') || is_terminal_unsafe(c));
    if !needs_quotes {
        return shown;
    }
    let mut out = String::with_capacity(shown.len() + 2);
    out.push('"');
    for c in shown.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            _ if is_terminal_unsafe(c) => escape_char(c, &mut out),
            _ => out.push(c),
        }
    }
    if truncated {
        use std::fmt::Write as _;
        let _ = write!(out, "…[+{} chars]", total - MAX_ARG_CHARS);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::{
        format_argv, is_terminal_unsafe, sanitize_bounded, sanitize_json, sanitize_multiline,
        sanitize_parser_error, sanitize_text,
    };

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
    #[test]
    fn terminal_unsafe_covers_tags_deprecated_format_and_fillers() {
        for c in [
            '\u{e0001}', // language tag
            '\u{e0020}', // tag space
            '\u{e0041}', // tag latin capital A
            '\u{e007f}', // cancel tag
            '\u{206a}',  // deprecated: inhibit symmetric swapping
            '\u{206f}',  // deprecated: nominal digit shapes
            '\u{fff9}',  // interlinear annotation anchor
            '\u{fffa}',
            '\u{fffb}',
            '\u{180e}', // mongolian vowel separator
            '\u{115f}', // hangul choseong filler
            '\u{1160}', // hangul jungseong filler
            '\u{17b4}', // khmer inherent aq
            '\u{17b5}', // khmer inherent aa
            '\u{2800}', // braille blank
            '\u{3164}', // hangul filler
            '\u{ffa0}', // halfwidth hangul filler
            '\u{034f}', // combining grapheme joiner
            '\u{2061}', // function application (invisible)
            '\u{2064}', // invisible plus
        ] {
            assert!(is_terminal_unsafe(c), "U+{:04X} must be unsafe", c as u32);
            let sanitized = sanitize_text(&format!("a{c}b"));
            assert_no_raw_controls(&sanitized);
            assert!(
                sanitized.contains(&format!("\\u{{{:x}}}", c as u32)),
                "{sanitized:?}"
            );
        }
        // Ordinary text, including RTL scripts, stays untouched.
        assert_eq!(sanitize_text("سلام hello"), "سلام hello");
    }

    #[test]
    fn terminal_parser_error_cannot_forge_line_via_crafted_argument() {
        // Clap echoes the offending argument: newline/tab inside it
        // must not create a fake prompt line in the rendered error.
        let rendered = "error: unexpected argument '--x\n  approve? [y/N] y\t' found\n\nUsage: veytron <COMMAND>\n";
        let sanitized = sanitize_parser_error(rendered);
        assert!(!sanitized.contains('\n'), "one line only: {sanitized:?}");
        assert!(!sanitized.contains('\t'), "{sanitized:?}");
        assert_no_raw_controls(&sanitized);
        assert!(sanitized.contains("\\n  approve? [y/N]"), "{sanitized}");
        // Bounded too: a huge crafted argument cannot flood.
        let huge = format!("error: '{}'", "a".repeat(100_000));
        let sanitized = sanitize_parser_error(&huge);
        assert!(sanitized.chars().count() < 4200, "{}", sanitized.len());
        assert!(sanitized.contains("truncated"), "{sanitized}");
    }

    #[test]
    fn terminal_sanitize_json_astral_unsafe_uses_surrogate_pair() {
        // Tag characters are astral: a single \uXXXXX would corrupt
        // the JSON; the sanitized form must parse back identically.
        let value = serde_json::json!({"text": "a\u{e0041}b\u{fff9}c"});
        let json = serde_json::to_string_pretty(&value).expect("serialize");
        let sanitized = sanitize_json(&json);
        assert_no_raw_controls_except_newlines(&sanitized);
        let parsed: serde_json::Value =
            serde_json::from_str(&sanitized).expect("sanitized JSON still parses");
        assert_eq!(parsed, value);
    }

    #[test]
    fn terminal_format_argv_caps_flood_with_visible_marker() {
        let argv = vec!["server".to_owned(), "x".repeat(5000)];
        let formatted = format_argv(&argv);
        assert!(formatted.chars().count() < 600, "{}", formatted.len());
        assert!(formatted.contains("[+4488 chars]"), "{formatted}");
        let many: Vec<String> = (0..200).map(|i| format!("arg{i}")).collect();
        let formatted = format_argv(&many);
        assert!(formatted.contains("[+136 more args]"), "{formatted}");
        assert!(!formatted.contains("arg199"), "{formatted}");
    }

    #[test]
    fn terminal_sanitize_bounded_marks_truncation() {
        let sanitized = sanitize_bounded(&"a".repeat(300), 200);
        assert!(sanitized.contains("[truncated 100 chars]"), "{sanitized}");
        assert_eq!(sanitize_bounded("short", 200), "short");
    }
}
