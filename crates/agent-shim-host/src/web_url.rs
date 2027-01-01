//! WHATWG URL / IDNA helpers (confined to `agent-shim-host` via `deny-boundaries.toml`)
//! matching JavaScript's `new URL` and `domainToASCII` semantics.

use agent_shim_core::config_parse::ParsedUrl;
use url::Position;

/// The parts of `text` when it parses as a URL, and nothing when it does not.
/// The port is empty for the scheme's default port, as `URL.port` gives it, and the digits otherwise.
#[must_use]
pub fn parse_url(text: &str) -> Option<ParsedUrl> {
    let url = url::Url::parse(text).ok()?;
    let at = |from: Position, to: Position| url[..from].len()..url[..to].len();
    Some(ParsedUrl {
        scheme: url.scheme().to_owned(),
        port: url.port().map(|port| port.to_string()).unwrap_or_default(),
        host: at(Position::BeforeHost, Position::AfterPort),
        path: at(Position::BeforePath, Position::AfterPath),
        href: url.into(),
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

/// Parsed URL fields needed by the Remote Control web-fetch proxy (`new URL(...)` + `dialHostOf`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWebUrl {
    pub href: String,
    pub protocol: String,
    pub dial_host: String,
    pub port: Option<u16>,
    pub effective_port: u16,
    pub path_and_query: String,
}

fn web_url_from_parsed(parsed: url::Url) -> ParsedWebUrl {
    let protocol = format!("{}:", parsed.scheme());
    let raw_host = parsed.host_str().unwrap_or("");
    let unbracketed = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let dial_host = unbracketed
        .strip_suffix('.')
        .unwrap_or(unbracketed)
        .to_owned();
    let port = parsed.port();
    let effective_port = port.unwrap_or_else(|| parsed.port_or_known_default().unwrap_or(0));
    let path_and_query = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_owned(),
    };
    ParsedWebUrl {
        href: parsed.into(),
        protocol,
        dial_host,
        port,
        effective_port,
        path_and_query,
    }
}

/// Parses an absolute URL string for SSRF-checked web proxy fetching.
#[must_use]
pub fn parse_web_url(raw: &str) -> Option<ParsedWebUrl> {
    url::Url::parse(raw).ok().map(web_url_from_parsed)
}

/// Resolves a potentially relative redirect `Location` against a `base` URL string.
#[must_use]
pub fn resolve_web_url(base: &str, relative: &str) -> Option<ParsedWebUrl> {
    let base_url = url::Url::parse(base).ok()?;
    base_url.join(relative).ok().map(web_url_from_parsed)
}

#[cfg(test)]
mod tests {
    use agent_shim_core::base_url::{display_base_url, redact_url_in, with_path};

    use super::*;

    #[test]
    fn a_base_url_is_shown_normalised_and_without_what_may_be_a_credential() {
        for (written, shown) in [
            (
                "https://user:secret@API.example.com:8443/v1?key=123#top",
                "https://api.example.com:8443/v1",
            ),
            ("https://api.example.com:443/", "https://api.example.com/"),
            ("https://api.example.com?key=123", "https://api.example.com"),
            (
                "http://u:p@[2001:DB8::1]:80/a/../b",
                "http://[2001:db8::1]/b",
            ),
            ("api.example.com", "(not a URL)"),
        ] {
            assert_eq!(display_base_url(written, &parse_url), shown);
        }
        let written = "https://user:secret@API.example.com/v1?key=123";
        let normalised = "no answer from https://user:secret@api.example.com/v1?key=123";
        let redacted = redact_url_in(normalised, written, &parse_url);
        assert_eq!(redacted, "no answer from https://api.example.com/v1");
        let extended = with_path(written, |path| format!("{path}/models"), &parse_url);
        assert_eq!(
            extended,
            "https://user:secret@api.example.com/v1/models?key=123"
        );
    }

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

    #[test]
    fn parse_and_resolve_web_url_handle_ipv6_root_dots_redirects_and_schemes() {
        let parsed = parse_web_url("https://[::1]:8443/a?b=1#frag").expect("valid v6");
        assert_eq!(parsed.protocol, "https:");
        assert_eq!(parsed.dial_host, "::1");
        assert_eq!(parsed.port, Some(8443));
        assert_eq!(parsed.effective_port, 8443);
        assert_eq!(parsed.path_and_query, "/a?b=1");

        let dotted = parse_web_url("http://example.com./path").expect("root dot");
        assert_eq!(dotted.dial_host, "example.com");
        assert_eq!(dotted.port, None);
        assert_eq!(dotted.effective_port, 80);

        let redirected = resolve_web_url(&parsed.href, "../next?x=2").expect("relative join");
        assert_eq!(redirected.href, "https://[::1]:8443/next?x=2");
        assert_eq!(redirected.path_and_query, "/next?x=2");

        let ftp = parse_web_url("file:///etc/passwd").expect("non-http scheme parses");
        assert_eq!(ftp.protocol, "file:");

        assert_eq!(parse_web_url("not a url"), None);
    }
}
