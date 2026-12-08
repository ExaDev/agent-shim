//! The URL parser a configuration document is checked with: the parts of a text that parses as a URL, as the URL constructor of JavaScript reports them.

use agent_shim_core::config_parse::ParsedUrl;

/// The scheme and the port of `text` when it parses as a URL, and nothing when it does not. The port is empty for the scheme's default port, as `URL.port` gives it, and the digits otherwise.
#[must_use]
pub fn parse_url(text: &str) -> Option<ParsedUrl> {
    let url = url::Url::parse(text).ok()?;
    Some(ParsedUrl {
        scheme: url.scheme().to_owned(),
        port: url.port().map(|port| port.to_string()).unwrap_or_default(),
    })
}
