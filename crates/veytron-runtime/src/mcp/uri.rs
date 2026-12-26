//! Resource URI allowlist enforcement (docs/04-integration/mcp-adapter.md
//! §2): scheme allowlist, exact or template match, `..` traversal,
//! absolute paths outside the granted roots, and internal-network
//! (SSRF) destinations are all rejected before anything is sent to the
//! server. The server performs the read, so a listed internal URI is
//! still refused here: listing is not approval.

use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

/// Why a resource URI was refused. The wire kind is always
/// `policy_denied`; this names the rule for the masked detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriDenied(pub &'static str);

impl std::fmt::Display for UriDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Allowlist inputs approved when the server was registered.
#[derive(Debug, Clone, Default)]
pub struct UriPolicy {
    /// Approved schemes, lowercase (e.g. `file`, `https`, `mem`).
    pub allowed_schemes: Vec<String>,
    /// Filesystem roots `file:` URIs must stay inside. Empty means no
    /// `file:` resource is readable at all (fail closed).
    pub path_grants: Vec<PathBuf>,
    /// When non-empty, network hosts must match one entry (exact, or
    /// `*.suffix` for subdomains). Internal hosts are refused either way.
    pub allowed_hosts: Vec<String>,
}

/// Splits `scheme:rest`, validating the scheme shape.
fn split_scheme(uri: &str) -> Result<(&str, &str), UriDenied> {
    if uri.chars().any(|c| c.is_control() || c == ' ' || c == '\\') {
        return Err(UriDenied("uri contains control, space or backslash"));
    }
    let (scheme, rest) = uri.split_once(':').ok_or(UriDenied("uri has no scheme"))?;
    let mut chars = scheme.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !first_ok || !rest_ok || rest.is_empty() {
        return Err(UriDenied("uri scheme is malformed"));
    }
    Ok((scheme, rest))
}

/// Percent-decodes one segment; rejects invalid escapes and decoded
/// separators or NUL, which are traversal smuggling attempts.
fn decode_segment(segment: &str) -> Result<String, UriDenied> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment
                .get(i + 1..i + 3)
                .ok_or(UriDenied("invalid percent escape"))?;
            let value =
                u8::from_str_radix(hex, 16).map_err(|_| UriDenied("invalid percent escape"))?;
            if matches!(value, 0 | b'/' | b'\\') {
                return Err(UriDenied("encoded path separator in uri segment"));
            }
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| UriDenied("uri segment is not utf-8"))
}

/// Rejects `.`/`..` segments after percent-decoding (repeatedly, so
/// double-encoding does not slip through), in the path portion.
fn reject_traversal(path: &str) -> Result<Vec<String>, UriDenied> {
    let mut segments = Vec::new();
    for raw in path.split('/') {
        if raw.is_empty() {
            continue;
        }
        let mut decoded = decode_segment(raw)?;
        // One more decode round catches %252e%252e style double encoding.
        if decoded.contains('%') {
            decoded = decode_segment(&decoded)?;
        }
        if decoded == ".." || decoded == "." {
            return Err(UriDenied("uri path traversal segment"));
        }
        segments.push(decoded);
    }
    Ok(segments)
}

/// True for hosts that must never be reached through a resource read:
/// loopback, private, link-local, CGNAT, documentation, multicast,
/// reserved and unspecified addresses, plus local naming suffixes and
/// non-canonical numeric host spellings.
#[must_use]
#[allow(clippy::case_sensitive_file_extension_comparisons)] // host is
// lowercased first; these are DNS suffixes, not file extensions
pub fn is_internal_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".lan")
        || host.ends_with(".home")
        || host.ends_with(".corp")
        || host.ends_with(".intranet")
    {
        return true;
    }
    // Bare integer / hex host spellings (2130706433, 0x7f000001) are
    // loopback in disguise for many resolvers; refuse them outright.
    if host.bytes().all(|b| b.is_ascii_digit())
        || host.starts_with("0x")
        || host.split('.').any(|part| {
            part.len() > 1 && part.starts_with('0') && part.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || (a == 100 && (64..=127).contains(&b)) // CGNAT 100.64/10
                || (a == 192 && b == 0) // 192.0.0/24, 192.0.2/24 handled above
                || (a == 198 && (b == 18 || b == 19)) // benchmarking 198.18/15
                || a >= 240 // reserved / class E
        }
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (ip.segments()[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (ip.segments()[0] & 0xffc0) == 0xfe80 // link local fe80::/10
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_internal_host(&v4.to_string()))
        }
        Err(_) => false,
    }
}

fn host_allowed(policy: &UriPolicy, host: &str) -> bool {
    if policy.allowed_hosts.is_empty() {
        return true;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    policy.allowed_hosts.iter().any(|pattern| {
        let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
        if let Some(suffix) = pattern.strip_prefix("*.") {
            host.len() > suffix.len() + 1
                && host.ends_with(suffix)
                && host[..host.len() - suffix.len()].ends_with('.')
        } else {
            pattern == host
        }
    })
}

/// Validates one concrete URI against the allowlist policy. Exact-match
/// and template-match checks against the registered resources happen in
/// the session; this is the scheme/traversal/SSRF/grant layer every URI
/// passes, listed or constructed.
///
/// # Errors
/// [`UriDenied`] naming the rule that refused the URI.
pub fn validate_uri(policy: &UriPolicy, uri: &str) -> Result<(), UriDenied> {
    let (scheme, rest) = split_scheme(uri)?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if !policy
        .allowed_schemes
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&scheme_lc))
    {
        return Err(UriDenied("uri scheme is not in the allowlist"));
    }
    // Query and fragment are not part of a resource identity here and
    // could be interpreted differently by the server; refuse them.
    if rest.contains(['?', '#']) {
        return Err(UriDenied("uri contains query or fragment"));
    }
    let (authority, path) = if let Some(after) = rest.strip_prefix("//") {
        match after.find('/') {
            Some(idx) => (Some(&after[..idx]), &after[idx..]),
            None => (Some(after), ""),
        }
    } else {
        (None, rest)
    };
    let segments = reject_traversal(path)?;

    if scheme_lc == "file" {
        return validate_file_uri(policy, authority, path, &segments);
    }
    if let Some(authority) = authority {
        if authority.contains('@') {
            return Err(UriDenied("uri authority contains userinfo"));
        }
        let host = authority
            .rsplit_once(':')
            .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
            .map_or(authority, |(host, _)| host);
        // Percent-encoded hosts are resolver-dependent; refuse.
        if host.contains('%') {
            return Err(UriDenied("uri host is percent-encoded"));
        }
        if is_internal_host(host) {
            return Err(UriDenied("uri host is an internal network address"));
        }
        if !host_allowed(policy, host) {
            return Err(UriDenied("uri host is not in the allowlist"));
        }
    }
    Ok(())
}

fn validate_file_uri(
    policy: &UriPolicy,
    authority: Option<&str>,
    path: &str,
    segments: &[String],
) -> Result<(), UriDenied> {
    match authority {
        None | Some("" | "localhost") => {}
        Some(_) => return Err(UriDenied("file uri authority is not local")),
    }
    if !path.starts_with('/') {
        return Err(UriDenied("file uri path is not absolute"));
    }
    if policy.path_grants.is_empty() {
        return Err(UriDenied("no path grant covers file resources"));
    }
    let mut candidate = PathBuf::from("/");
    for segment in segments {
        candidate.push(segment);
    }
    // Resolve symlinks for the existing prefix so a link inside a grant
    // cannot point outside it.
    let resolved =
        canonicalize_lenient(&candidate).ok_or(UriDenied("file uri path cannot be resolved"))?;
    let inside = policy.path_grants.iter().any(|grant| {
        canonicalize_lenient(grant)
            .is_some_and(|root| resolved == root || resolved.starts_with(&root))
    });
    if inside {
        Ok(())
    } else {
        Err(UriDenied("file uri path is outside the granted roots"))
    }
}

/// Canonicalizes the existing prefix of `path`, appending the rest.
/// `None` when the non-existing tail climbs with `..`.
#[must_use]
pub fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    let mut existing = path;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            let mut resolved = canonical;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return Some(resolved);
        }
        if existing
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return None;
        }
        tail.push(existing.file_name()?.to_owned());
        existing = existing.parent()?;
    }
}

/// One `{variable}` placeholder in a URI template.
#[must_use]
pub fn template_variables(template: &str) -> Vec<String> {
    let mut vars = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}') else {
            break;
        };
        let name = &rest[open + 1..open + close];
        // RFC 6570 operators (+#./;?&) are not supported: a variable is a
        // plain name, substituted as one encoded segment.
        if !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !vars.iter().any(|v: &String| v == name)
        {
            vars.push(name.to_owned());
        }
        rest = &rest[open + close + 1..];
    }
    vars
}

/// True when `template` is well-formed for this adapter: every `{...}`
/// is a plain variable name and braces balance.
#[must_use]
pub fn template_is_supported(template: &str) -> bool {
    let mut depth = 0_i32;
    let mut current = String::new();
    for c in template.chars() {
        match c {
            '{' => {
                depth += 1;
                if depth > 1 {
                    return false;
                }
                current.clear();
            }
            '}' => {
                depth -= 1;
                if depth < 0
                    || current.is_empty()
                    || !current
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    return false;
                }
            }
            _ => {
                if depth == 1 {
                    current.push(c);
                }
            }
        }
    }
    depth == 0
}

/// Builds a URI from a template and string parameters. Parameter values
/// are single-segment data: separators, traversal and scheme smuggling
/// are refused, and the result must still pass [`validate_uri`].
///
/// # Errors
/// [`UriDenied`] for a missing/unsafe parameter or a result that fails
/// the allowlist layer.
pub fn expand_template(
    policy: &UriPolicy,
    template: &str,
    params: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, UriDenied> {
    if !template_is_supported(template) {
        return Err(UriDenied("uri template uses unsupported syntax"));
    }
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let close = rest[open..]
            .find('}')
            .ok_or(UriDenied("uri template is malformed"))?;
        let name = &rest[open + 1..open + close];
        let value = params
            .get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or(UriDenied(
                "uri template parameter is missing or not a string",
            ))?;
        if value.is_empty()
            || value == ".."
            || value == "."
            || value.chars().any(|c| {
                c.is_control() || matches!(c, '/' | '\\' | ':' | '?' | '#' | '@' | '%' | ' ')
            })
        {
            return Err(UriDenied("uri template parameter is unsafe"));
        }
        out.push_str(value);
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    validate_uri(policy, &out)?;
    // The constructed URI must match the template shape exactly, so a
    // parameter cannot widen the match beyond its placeholder.
    if !template_matches(template, &out) {
        return Err(UriDenied("constructed uri does not match its template"));
    }
    Ok(out)
}

/// Exact-shape match of a concrete URI against a template: literal parts
/// must match byte for byte and each variable captures a non-empty run
/// without `/`.
#[must_use]
pub fn template_matches(template: &str, uri: &str) -> bool {
    let mut rest = uri;
    let mut template_rest = template;
    loop {
        match template_rest.find('{') {
            None => return rest == template_rest,
            Some(open) => {
                let literal = &template_rest[..open];
                let Some(stripped) = rest.strip_prefix(literal) else {
                    return false;
                };
                rest = stripped;
                let Some(close) = template_rest[open..].find('}') else {
                    return false;
                };
                let after = &template_rest[open + close + 1..];
                // Capture up to the next literal (or end), no separator.
                let next_literal_end = after.find('{').unwrap_or(after.len());
                let next_literal = &after[..next_literal_end];
                if next_literal.is_empty() && after.is_empty() {
                    return !rest.is_empty() && !rest.contains('/');
                }
                let Some(pos) = rest.find(next_literal) else {
                    return false;
                };
                let captured = &rest[..pos];
                if captured.is_empty() || captured.contains('/') {
                    return false;
                }
                rest = &rest[pos..];
                template_rest = after;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> UriPolicy {
        UriPolicy {
            allowed_schemes: vec!["file".into(), "https".into(), "mem".into()],
            path_grants: vec![PathBuf::from("/tmp")],
            allowed_hosts: Vec::new(),
        }
    }

    #[test]
    fn ssrf_and_traversal_denied() {
        let policy = policy();
        for uri in [
            "https://169.254.169.254/latest/meta-data",
            "https://127.0.0.1/admin",
            "https://[::1]/admin",
            "https://[fd00::1]/admin",
            "https://10.0.0.5/internal",
            "https://192.168.1.1/router",
            "https://localhost:8080/x",
            "https://metadata.google.internal/computeMetadata/v1",
            "https://2130706433/x",
            "https://0x7f000001/x",
            "https://user@example.com/x",
            "file:///tmp/../etc/passwd",
            "file:///tmp/%2e%2e/etc/passwd",
            "file:///tmp/%252e%252e/etc/passwd",
            "file:///etc/passwd",
            "gopher://example.com/x",
            "https://example.com/%2e%2e/admin",
        ] {
            assert!(validate_uri(&policy, uri).is_err(), "{uri} must be denied");
        }
        for uri in [
            "https://example.com/doc",
            "mem://beta/note",
            "file:///tmp/readme.txt",
        ] {
            assert!(validate_uri(&policy, uri).is_ok(), "{uri} must pass");
        }
    }

    #[test]
    fn template_expansion_is_segment_bound() {
        let policy = policy();
        let mut params = serde_json::Map::new();
        params.insert("name".into(), serde_json::json!("readme"));
        assert_eq!(
            expand_template(&policy, "file:///tmp/{name}.txt", &params).expect("expand"),
            "file:///tmp/readme.txt"
        );
        params.insert("name".into(), serde_json::json!("../etc/passwd"));
        assert!(expand_template(&policy, "file:///tmp/{name}.txt", &params).is_err());
        params.insert("name".into(), serde_json::json!("a/b"));
        assert!(expand_template(&policy, "file:///tmp/{name}.txt", &params).is_err());
        assert!(template_matches(
            "file:///tmp/{name}.txt",
            "file:///tmp/readme.txt"
        ));
        assert!(!template_matches(
            "file:///tmp/{name}.txt",
            "file:///tmp/sub/readme.txt"
        ));
    }
}
