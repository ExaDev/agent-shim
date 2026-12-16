//! WHATWG URL / IDNA helpers (confined to `agent-shim-host` via `deny-boundaries.toml`)
//! matching JavaScript's `new URL` and `domainToASCII` semantics.

use agent_shim_core::config_parse::ParsedUrl;

/// The scheme and the port of `text` when it parses as a URL, and nothing when it does not.
/// The port is empty for the scheme's default port, as `URL.port` gives it, and the digits otherwise.
#[must_use]
pub fn parse_url(text: &str) -> Option<ParsedUrl> {
    let url = url::Url::parse(text).ok()?;
    Some(ParsedUrl {
        scheme: url.scheme().to_owned(),
        port: url.port().map(|port| port.to_string()).unwrap_or_default(),
    })
}

/// Converts a host domain string to its ASCII IDNA form via WHATWG / UTS-46 (`domainToASCII`),
/// returning `None` when the host is invalid or non-domain.
#[must_use]
pub fn domain_to_ascii(host: &str) -> Option<String> {
    match url::Host::parse(host).ok()? {
        url::Host::Domain(ascii) if !ascii.is_empty() => Some(ascii),
        _ => None,
    }
}

/// Canonicalizes an unbracketed IPv6 address string according to WHATWG URL serialization
/// (lowercase, compressed, v4-mapped tail formatted as hex), without surrounding brackets.
#[must_use]
pub fn canonical_ipv6_literal(literal: &str) -> Option<String> {
    let url = url::Url::parse(&format!("http://[{literal}]/")).ok()?;
    let host = url.host_str()?;
    Some(
        host.strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or(host)
            .to_owned(),
    )
}

const TARGET_BASE: &str = "http://127.0.0.1";

/// Resolves an HTTP request target to its single canonical `pathname + search` form via WHATWG URL,
/// returning `None` for malformed targets or paths whose re-resolution diverges (e.g., leading `//`).
#[must_use]
pub fn canonical_request_target(target: Option<&str>) -> Option<String> {
    let raw = target.unwrap_or("/");
    let base = url::Url::parse(TARGET_BASE).ok()?;
    let parsed = if raw.starts_with('/') {
        url::Url::parse(&format!("{TARGET_BASE}{raw}")).ok()?
    } else {
        base.join(raw).ok()?
    };
    let canonical = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_owned(),
    };
    let reparsed = base.join(&canonical).ok()?;
    (reparsed.path() == parsed.path()).then_some(canonical)
}

/// Extracts `(host, port)` from an `http://` or `https://` base URL, stripping IPv6 brackets
/// and any trailing DNS root dot.
///
/// # Errors
///
/// Returns an error string when `base_url` does not parse or uses a scheme other than `http`/`https`.
pub fn dial_target_of(base_url: &str) -> Result<(String, u16), String> {
    let parsed =
        url::Url::parse(base_url).map_err(|err| format!("invalid URL {base_url}: {err}"))?;
    let default_port = match parsed.scheme() {
        "http" => 80u16,
        "https" => 443u16,
        other => {
            return Err(format!(
                "{other}: is not a scheme a provider's base URL can have"
            ));
        }
    };
    let raw_host = parsed
        .host_str()
        .ok_or_else(|| format!("URL {base_url} names no host"))?;
    let unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let host = unbracketed
        .strip_suffix('.')
        .unwrap_or(unbracketed)
        .to_owned();
    let port = parsed.port().unwrap_or(default_port);
    Ok((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_to_ascii_matches_whatwg_cases() {
        assert_eq!(
            domain_to_ascii("bücher.example").as_deref(),
            Some("xn--bcher-kva.example")
        );
        assert_eq!(
            domain_to_ascii("münchen.de").as_deref(),
            Some("xn--mnchen-3ya.de")
        );
        assert_eq!(
            domain_to_ascii("例え.jp").as_deref(),
            Some("xn--r8jz45g.jp")
        );
        assert_eq!(domain_to_ascii("\u{0378}.example"), None);
    }

    #[test]
    fn canonical_ipv6_literal_normalizes_spellings() {
        assert_eq!(
            canonical_ipv6_literal("2001:DB8::1").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(
            canonical_ipv6_literal("0:0:0:0:0:0:0:1").as_deref(),
            Some("::1")
        );
        assert_eq!(
            canonical_ipv6_literal("::ffff:127.0.0.1").as_deref(),
            Some("::ffff:7f00:1")
        );
    }

    #[test]
    fn canonical_request_target_collapses_dots_and_rejects_protocol_relative() {
        assert_eq!(
            canonical_request_target(Some("/v1/messages?beta=true")).as_deref(),
            Some("/v1/messages?beta=true")
        );
        assert_eq!(
            canonical_request_target(Some("/v1/a/../messages")).as_deref(),
            Some("/v1/messages")
        );
        assert_eq!(
            canonical_request_target(Some("https://api.anthropic.com/v1/messages")).as_deref(),
            Some("/v1/messages")
        );
        assert_eq!(
            canonical_request_target(Some("//evil.com/v1/messages")),
            None
        );
        assert_eq!(
            canonical_request_target(Some("https://host:99999/v1")),
            None
        );
        assert_eq!(canonical_request_target(None).as_deref(), Some("/"));
    }

    #[test]
    fn dial_target_of_resolves_defaults_and_rejects_non_http() {
        assert_eq!(
            dial_target_of("https://api.anthropic.com./v1").unwrap(),
            ("api.anthropic.com".to_owned(), 443)
        );
        assert_eq!(
            dial_target_of("http://[::1]:8080/x").unwrap(),
            ("::1".to_owned(), 8080)
        );
        assert!(dial_target_of("ftp://example.com").is_err());
    }
}
