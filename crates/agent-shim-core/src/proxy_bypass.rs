//! Whether an entry of the proxy bypass list is written as the proxy variable can hold it.

const MAX_LABEL_LENGTH: usize = 63;
const MAX_NAME_LENGTH: usize = 253;

/// A dotted-decimal IPv4 address: four parts, each a whole number from 0 to 255 without a leading zero.
pub fn is_dotted_decimal_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 3
                && part.bytes().all(|byte| byte.is_ascii_digit())
                && (*part == "0" || !part.starts_with('0'))
                && part.parse::<u32>().is_ok_and(|octet| octet <= 255)
        })
}

fn is_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    let word = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'_';
    !bytes.is_empty()
        && bytes.first().is_some_and(word)
        && bytes.last().is_some_and(word)
        && bytes.iter().all(|byte| word(byte) || *byte == b'-')
}

/// What is wrong with a host name, or None when it is one: within the lengths a name and a label may have, made of letters, digits, underscores and interior hyphens in non-empty dot-separated labels, and not a numeric host that is not a dotted-decimal address.
pub fn dns_name_problem(name: &str) -> Option<&'static str> {
    if name.encode_utf16().count() > MAX_NAME_LENGTH {
        return Some("a host longer than 253 characters");
    }
    let labels: Vec<&str> = name.split('.').collect();
    if labels
        .iter()
        .any(|label| label.encode_utf16().count() > MAX_LABEL_LENGTH)
    {
        return Some("a host with a label longer than 63 characters");
    }
    if !labels.iter().all(|label| is_label(label)) {
        return Some(
            "a host that is not letters, digits, underscores and interior hyphens in non-empty dot-separated labels",
        );
    }
    let last = labels.last().copied().unwrap_or("");
    let numeric = !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit())
        || last
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("0x"))
            && last[2..].bytes().all(|byte| byte.is_ascii_hexdigit());
    numeric.then_some("a numeric host that is not a dotted-decimal IPv4 address")
}

/// What is wrong with an entry of the bypass list, or None when it is a host name or an IPv4 address written as the proxy variable can hold it.
pub fn proxy_bypass_syntax_problem(entry: &str) -> Option<&'static str> {
    let trimmed = entry.trim_matches(crate::sanitise::is_js_space);
    if entry.is_empty() || entry != trimmed {
        return Some("is empty or has surrounding whitespace");
    }
    if entry == "*" {
        return Some("would take every host off the door, provider traffic included");
    }
    if entry.starts_with('*') {
        return Some(
            "uses a wildcard; write the domain with a leading dot (.example.com) to cover its subdomains",
        );
    }
    if entry.chars().any(|character| {
        crate::sanitise::is_js_space(character)
            || matches!(character, ',' | '/' | '@' | '?' | '#' | '[' | ']')
    }) || entry.contains("://")
    {
        return Some(
            "is not a host: it contains whitespace, a comma, a bracket, a scheme, a path or a credential",
        );
    }
    if entry.contains(':') {
        return Some("has a port, which the proxy variable cannot express: list the host alone");
    }
    let host = entry.strip_prefix('.').unwrap_or(entry);
    if is_dotted_decimal_ipv4(entry) || dns_name_problem(host).is_none() {
        None
    } else {
        Some("is not a host name or an IPv4 address")
    }
}
