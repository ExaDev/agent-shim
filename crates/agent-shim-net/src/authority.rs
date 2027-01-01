//! Dial authority parsing and canonicalization.

use std::net::Ipv6Addr;

use agent_shim_core::proxy_bypass::{dns_name_problem, is_dotted_decimal_ipv4};
use agent_shim_host::{canonical_ipv6_literal, domain_to_ascii};

/// Largest valid TCP listener/destination port.
pub const MAX_TCP_PORT: u16 = 65_535;

/// Validated, canonicalized dial target authority (`host` without IPv6 brackets or
/// trailing root dot, plus resolved TCP `port`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialAuthority {
    pub host: String,
    pub port: u16,
}

/// Refusal reason returned when an authority cannot be dialled safely. Never echoes
/// client input back in the message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialAuthorityRefusal {
    pub refusal: String,
}

fn without_root_dot(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

fn has_disallowed_authority_char(authority: &str) -> bool {
    authority
        .chars()
        .any(|c| c.is_whitespace() || c == '\u{feff}' || matches!(c, '/' | '?' | '#' | '\\'))
}

fn bare_zone(literal: &str) -> String {
    if let Some(pos) = literal.find("%25") {
        let mut out = String::with_capacity(literal.len() - 2);
        out.push_str(&literal[..pos + 1]);
        out.push_str(&literal[pos + 3..]);
        out
    } else {
        literal.to_owned()
    }
}

fn is_valid_ipv6_with_optional_zone(literal: &str) -> bool {
    if let Some((addr_part, zone)) = literal.split_once('%') {
        !zone.is_empty() && addr_part.parse::<Ipv6Addr>().is_ok()
    } else {
        literal.parse::<Ipv6Addr>().is_ok()
    }
}

fn canonical_literal(literal: &str) -> Option<String> {
    if let Some((addr_part, zone)) = literal.split_once('%') {
        Some(format!("{}%{zone}", addr_part.to_ascii_lowercase()))
    } else {
        canonical_ipv6_literal(literal)
    }
}

fn parse_port(text: &str) -> Result<u16, String> {
    if text.is_empty() {
        return Err("has no port after the colon".to_owned());
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err("has a port that is not a number".to_owned());
    }
    match text.parse::<u16>() {
        Ok(port) if port >= 1 => Ok(port),
        _ => Err(format!("has a port outside 1 to {MAX_TCP_PORT}")),
    }
}

fn canonical_name_of(host: &str) -> Result<String, DialAuthorityRefusal> {
    let lower_owned = host.to_lowercase();
    let rooted = without_root_dot(&lower_owned);
    if rooted.is_empty() {
        return Err(DialAuthorityRefusal {
            refusal: "an authority that names no host".to_owned(),
        });
    }
    let lowered = if rooted.is_ascii() {
        rooted.to_owned()
    } else {
        domain_to_ascii(rooted).ok_or_else(|| DialAuthorityRefusal {
            refusal: "a host that does not convert to an ASCII name".to_owned(),
        })?
    };
    if is_dotted_decimal_ipv4(&lowered) {
        return Ok(lowered);
    }
    if let Some(problem) = dns_name_problem(&lowered) {
        return Err(DialAuthorityRefusal {
            refusal: problem.to_owned(),
        });
    }
    Ok(lowered)
}

/// Parses an authority (`host`, `host:port`, `[v6]` or `[v6]:port`), defaulting to
/// `default_port` when no explicit port is given.
///
/// # Errors
///
/// Returns [`DialAuthorityRefusal`] when the authority contains userinfo, paths/whitespace,
/// numeric IPv4 shorthands, unbracketed IPv6 literals, non-IDNA strings, or invalid ports.
pub fn parse_dial_authority(
    authority: &str,
    default_port: u16,
) -> Result<DialAuthority, DialAuthorityRefusal> {
    if authority.contains('@') {
        return Err(DialAuthorityRefusal {
            refusal: "an authority with userinfo cannot be dialled".to_owned(),
        });
    }
    if has_disallowed_authority_char(authority) {
        return Err(DialAuthorityRefusal {
            refusal: "an authority holds whitespace, a path, a query or a fragment".to_owned(),
        });
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_rel) = after_open.find(']') else {
            return Err(DialAuthorityRefusal {
                refusal: "an authority with an unterminated bracket".to_owned(),
            });
        };
        let literal = bare_zone(&after_open[..close_rel]);
        let rest = &after_open[close_rel + 1..];
        if literal.is_empty() {
            return Err(DialAuthorityRefusal {
                refusal: "an authority that names no host".to_owned(),
            });
        }
        if !is_valid_ipv6_with_optional_zone(&literal) {
            return Err(DialAuthorityRefusal {
                refusal: "a bracketed host that is not an IPv6 literal".to_owned(),
            });
        }
        if !rest.is_empty() && !rest.starts_with(':') {
            return Err(DialAuthorityRefusal {
                refusal: "an authority with text after the closing bracket other than a port"
                    .to_owned(),
            });
        }
        let port = if rest.is_empty() {
            default_port
        } else {
            parse_port(&rest[1..]).map_err(|msg| DialAuthorityRefusal {
                refusal: format!("an authority that {msg}"),
            })?
        };
        let canonical = canonical_literal(&literal).ok_or_else(|| DialAuthorityRefusal {
            refusal: "a bracketed host that is not an IPv6 literal".to_owned(),
        })?;
        return Ok(DialAuthority {
            host: canonical,
            port,
        });
    }

    let colons = authority.bytes().filter(|&b| b == b':').count();
    if colons > 1 {
        return Err(DialAuthorityRefusal {
            refusal: "an unbracketed IPv6 literal, which must be written in brackets".to_owned(),
        });
    }
    let (host, port_part) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host.is_empty() {
        return Err(DialAuthorityRefusal {
            refusal: "an authority that names no host".to_owned(),
        });
    }
    if host.contains(['[', ']']) {
        return Err(DialAuthorityRefusal {
            refusal: "an authority with brackets round something other than an IPv6 literal"
                .to_owned(),
        });
    }
    let name = canonical_name_of(host)?;
    let port = match port_part {
        None => default_port,
        Some(text) => parse_port(text).map_err(|msg| DialAuthorityRefusal {
            refusal: format!("an authority that {msg}"),
        })?,
    };
    Ok(DialAuthority { host: name, port })
}

/// Parses a CONNECT request target authority with default port `443`.
#[must_use]
pub fn parse_connect_target(authority: &str) -> Option<DialAuthority> {
    parse_dial_authority(authority, 443).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT_PORT: u16 = 443;

    #[test]
    fn host_grammar_matches_ascii_oracle() {
        for code in 0u8..128u8 {
            let ch = char::from(code);
            if ch == ':' {
                continue;
            }
            let single = format!("{ch}:{DEFAULT_PORT}");
            let single_res = parse_dial_authority(&single, DEFAULT_PORT);
            if ch.is_ascii_alphabetic() || ch == '_' {
                assert_eq!(
                    single_res,
                    Ok(DialAuthority {
                        host: ch.to_ascii_lowercase().to_string(),
                        port: DEFAULT_PORT
                    }),
                    "single {code}"
                );
            } else {
                assert!(single_res.is_err(), "single should refuse {code}");
            }

            let mid = format!("a{ch}b:{DEFAULT_PORT}");
            let mid_res = parse_dial_authority(&mid, DEFAULT_PORT);
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                assert_eq!(
                    mid_res,
                    Ok(DialAuthority {
                        host: format!("a{}b", ch.to_ascii_lowercase()),
                        port: DEFAULT_PORT
                    }),
                    "mid {code}"
                );
            } else {
                assert!(mid_res.is_err(), "mid should refuse {code}");
            }
        }
    }

    #[test]
    fn accepts_same_spellings_and_idna_as_ts() {
        let cases = [
            ("api.anthropic.com", "api.anthropic.com"),
            ("API.Anthropic.COM", "api.anthropic.com"),
            ("api.anthropic.com.", "api.anthropic.com"),
            ("localhost", "localhost"),
            ("localhost.", "localhost"),
            ("a_b.c", "a_b.c"),
            ("_dmarc.example.com", "_dmarc.example.com"),
            ("my_service", "my_service"),
            ("bücher.example", "xn--bcher-kva.example"),
            ("BÜCHER.example.", "xn--bcher-kva.example"),
            ("münchen.de", "xn--mnchen-3ya.de"),
            ("例え.jp", "xn--r8jz45g.jp"),
            ("127.0.0.1", "127.0.0.1"),
            ("127.0.0.1.", "127.0.0.1"),
            ("0x.example", "0x.example"),
            ("123abc.example", "123abc.example"),
            ("example.com1", "example.com1"),
            ("a1.b2.c3", "a1.b2.c3"),
            ("1host", "1host"),
            ("a-_-b", "a-_-b"),
            ("xn--bcher-kva.example", "xn--bcher-kva.example"),
            ("0.0.0.0", "0.0.0.0"),
            ("255.255.255.255", "255.255.255.255"),
            ("[::1]", "::1"),
            ("[2001:DB8::1]", "2001:db8::1"),
            ("[::ffff:127.0.0.1]", "::ffff:7f00:1"),
            ("[fe80::1]", "fe80::1"),
            ("[::]", "::"),
            ("[0:0:0:0:0:0:0:1]", "::1"),
        ];
        for (written, expected) in cases {
            assert_eq!(
                parse_dial_authority(&format!("{written}:8443"), DEFAULT_PORT),
                Ok(DialAuthority {
                    host: expected.to_owned(),
                    port: 8443,
                }),
                "{written}"
            );
        }
        assert_eq!(
            parse_dial_authority("[fe80::1%25Eth0]:1", DEFAULT_PORT),
            Ok(DialAuthority {
                host: "fe80::1%Eth0".to_owned(),
                port: 1
            })
        );
        assert_eq!(
            parse_dial_authority("[fe80::1%Eth0]:1", DEFAULT_PORT),
            Ok(DialAuthority {
                host: "fe80::1%Eth0".to_owned(),
                port: 1
            })
        );
    }

    #[test]
    fn refuses_numeric_shorthands_bad_ports_root_dots_and_never_echoes_marker() {
        for bad in [
            "127.1",
            "0x7f.1",
            "0x7f000001",
            "2130706433",
            "017700000001",
            "127.0.1",
            "1.2.3",
            "256.1.1.1",
            "1.2.3.4.5",
            "010.0.0.1",
            "0x7f.0x0.0x0.0x1",
            "1",
            ".",
            "a..",
            "a..b",
            "-a",
            "a-",
            ".a",
            "%25",
            "host%20x",
            "host,evil",
            "*",
        ] {
            assert!(
                parse_dial_authority(&format!("{bad}:{DEFAULT_PORT}"), DEFAULT_PORT).is_err(),
                "expected refusal for {bad}"
            );
        }
        assert!(parse_dial_authority("a:0", DEFAULT_PORT).is_err());
        assert!(parse_dial_authority("a:65536", DEFAULT_PORT).is_err());
        assert!(parse_dial_authority("a:", DEFAULT_PORT).is_err());
        assert!(parse_dial_authority("user@host:443", DEFAULT_PORT).is_err());
        assert!(parse_dial_authority("host/path:443", DEFAULT_PORT).is_err());
        assert!(parse_dial_authority("::1", DEFAULT_PORT).is_err());
        assert!(parse_dial_authority("\u{0378}.example", DEFAULT_PORT).is_err());

        let marker = "canarymarker";
        for bad in [
            format!("{marker}@host:443"),
            format!("host/{marker}:443"),
            format!("[{marker}]:443"),
            format!("{marker}:99999"),
            format!("host:{marker}"),
        ] {
            let err = parse_dial_authority(&bad, DEFAULT_PORT).unwrap_err();
            assert!(!err.refusal.to_ascii_lowercase().contains(marker));
        }

        let max_label = "a".repeat(63);
        assert!(parse_dial_authority(&max_label, DEFAULT_PORT).is_ok());
        assert!(parse_dial_authority(&format!("{max_label}a"), DEFAULT_PORT).is_err());
    }

    #[test]
    fn a_host_without_a_port_takes_the_default_one() {
        for (written, host) in [("api.example.com", "api.example.com"), ("[::1]", "::1")] {
            assert_eq!(
                parse_dial_authority(written, DEFAULT_PORT),
                Ok(DialAuthority {
                    host: host.to_owned(),
                    port: DEFAULT_PORT
                })
            );
        }
        let longest = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(61));
        assert_eq!(longest.len(), 253);
        assert!(parse_dial_authority(&longest, DEFAULT_PORT).is_ok());
        assert!(parse_dial_authority(&format!("{longest}a"), DEFAULT_PORT).is_err());
    }

    #[test]
    fn each_refusal_names_its_own_problem() {
        for (authority, problem) in [
            ("", "names no host"),
            (":443", "names no host"),
            ("host:", "no port after the colon"),
            ("host:abc", "not a number"),
            ("host:443abc", "not a number"),
            ("host:0", "outside 1 to 65535"),
            ("host:65536", "outside 1 to 65535"),
            ("host:-1", "not a number"),
            ("a:b:c", "unbracketed IPv6 literal"),
            ("::1", "unbracketed IPv6 literal"),
            ("::1:443", "unbracketed IPv6 literal"),
            ("[::1", "unterminated bracket"),
            ("[::1]x", "after the closing bracket"),
            ("[::1]:", "no port after the colon"),
            ("[::1]:abc", "not a number"),
            ("[]:443", "names no host"),
            ("[example.com]:443", "not an IPv6 literal"),
            ("[[::1]]:443", "not an IPv6 literal"),
            ("[127.0.0.1]:443", "not an IPv6 literal"),
            ("user@host:443", "userinfo"),
            ("user:pw@[::1]:443", "userinfo"),
            ("ho]st:443", "brackets"),
            ("ho[st:443", "brackets"),
            ("host name:443", "whitespace"),
            ("host/path:443", "path"),
        ] {
            let refused = parse_dial_authority(authority, DEFAULT_PORT).unwrap_err();
            assert!(
                refused.refusal.contains(problem),
                "{authority}: {}",
                refused.refusal
            );
        }
    }
}
