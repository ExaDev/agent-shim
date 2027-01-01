//! How a provider's base URL is printed and extended, read with the parser every configured URL was accepted by.

use crate::config_parse::UrlParser;

/// A base URL as anything printed shows it: scheme, host, port and path, without the userinfo, query and fragment, which may carry a credential. A text that is no URL is shown as a placeholder, since which part of it is a credential cannot be told.
#[must_use]
pub fn display_base_url(base_url: &str, parse_url: UrlParser<'_>) -> String {
    let Some(url) = parse_url(base_url) else {
        return "(not a URL)".to_owned();
    };
    let written_before_query = base_url.split(['?', '#']).next().unwrap_or(base_url);
    let path = match &url.href[url.path] {
        "/" if !written_before_query.ends_with('/') => "",
        path => path,
    };
    format!("{}://{}{path}", url.scheme, &url.href[url.host])
}

/// `text` with every occurrence of `url`, as written and as the URL parser normalises it, replaced by [`display_base_url`].
#[must_use]
pub fn redact_url_in(text: &str, url: &str, parse_url: UrlParser<'_>) -> String {
    let shown = display_base_url(url, parse_url);
    let as_written = text.replace(url, &shown);
    match parse_url(url) {
        Some(parsed) => as_written.replace(&parsed.href, &shown),
        None => as_written,
    }
}

/// `base_url` with its path replaced by what `path_of` makes of it, keeping its query, where a base URL may carry the provider's key. What `path_of` adds is written as a URL writes it. A text that is no URL is returned as it is, for the request made of it to refuse.
#[must_use]
pub fn with_path(
    base_url: &str,
    path_of: impl FnOnce(&str) -> String,
    parse_url: UrlParser<'_>,
) -> String {
    let Some(mut url) = parse_url(base_url) else {
        return base_url.to_owned();
    };
    let path = path_of(&url.href[url.path.clone()]);
    url.href.replace_range(url.path, &path);
    url.href
}
