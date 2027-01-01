//! Bounded request-body capture, replay-tee head scanning (`64 KiB`), and `POST /v1/messages` web-search lending substitution.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use http::HeaderValue;
use http::header::AUTHORIZATION;
use http_body_util::BodyExt;
use tokio::sync::mpsc;

use agent_shim_core::credentials::lending::{
    WEB_SEARCH_BODY_CAP_BYTES, is_web_search_request_body,
};
use agent_shim_net::http_client::{BoxBody, channel_body, full_body};

use crate::route::{RoutedRequest, declared_length};
use crate::top_level_json::{
    TopLevelModel, has_several_top_level_models, is_json_whitespace, top_level_model,
};

/// Head-scan cap (`REQUEST_SCAN_CAP_BYTES = 64 KiB`).
pub const REQUEST_SCAN_CAP_BYTES: usize = 64 * 1024;

/// Outcome of reading a request body under a byte ceiling (`CappedBody`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CappedBody {
    Read(Bytes),
    TooLarge,
}

/// Drains the remainder of an abandoned request stream asynchronously so sending an early HTTP
/// refusal never resets the underlying socket while the client is still uploading.
pub fn abandon_body(mut body: BoxBody) {
    tokio::spawn(async move {
        while let Some(res) = body.frame().await {
            if res.is_err() {
                break;
            }
        }
    });
}

/// Collects `body` up to `limit_bytes`, returning [`CappedBody::TooLarge`] and draining any
/// remaining frames asynchronously once `limit_bytes` is exceeded (`readCappedBody`).
///
/// # Errors
///
/// Returns an error string if reading frames from `body` fails before completion.
pub async fn read_capped_body(mut body: BoxBody, limit_bytes: usize) -> Result<CappedBody, String> {
    let mut chunks = Vec::new();
    while let Some(res) = body.frame().await {
        let frame = res.map_err(|err| err.to_string())?;
        if let Some(data) = frame.data_ref() {
            if chunks.len().saturating_add(data.len()) > limit_bytes {
                abandon_body(body);
                return Ok(CappedBody::TooLarge);
            }
            chunks.extend_from_slice(data);
        }
    }
    Ok(CappedBody::Read(Bytes::from(chunks)))
}

/// Head facts extracted without buffering an entire large conversation (`RequestScan`), alongside
/// `replayed` carrying the full unbroken request body.
pub struct RequestScan {
    pub whole: bool,
    pub bytes: Option<Bytes>,
    pub model: Option<String>,
    pub too_large: bool,
    pub head_bytes: usize,
    pub has_image: bool,
    pub tools_present: bool,
    pub thinking: bool,
    pub max_tokens: Option<u64>,
    pub is_count_tokens: bool,
    pub replayed: RoutedRequest,
    inspect_source: Bytes,
    inspect_len: Option<usize>,
    several_cache: OnceLock<bool>,
}

impl std::fmt::Debug for RequestScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestScan")
            .field("whole", &self.whole)
            .field("model", &self.model)
            .field("too_large", &self.too_large)
            .field("head_bytes", &self.head_bytes)
            .field("has_image", &self.has_image)
            .field("tools_present", &self.tools_present)
            .field("thinking", &self.thinking)
            .field("max_tokens", &self.max_tokens)
            .field("is_count_tokens", &self.is_count_tokens)
            .finish_non_exhaustive()
    }
}

impl RequestScan {
    /// Lazily walks up to `inspect_bytes` (or whole body) to detect duplicate `"model"` keys.
    #[must_use]
    pub fn has_several_model_fields(&self) -> bool {
        *self.several_cache.get_or_init(|| {
            if self.whole {
                has_several_top_level_models(&self.inspect_source)
            } else if let Some(limit) = self.inspect_len {
                let end = limit.min(self.inspect_source.len());
                has_several_top_level_models(&self.inspect_source[..end])
            } else {
                false
            }
        })
    }

    /// Returns the scanned opening bytes of the request body (exact prefix of `replayed.body`).
    #[must_use]
    pub fn head_bytes_buf(&self) -> Bytes {
        self.inspect_source.clone()
    }
}

fn skip_ws(bytes: &[u8], mut at: usize) -> usize {
    while at < bytes.len() && is_json_whitespace(bytes[at]) {
        at += 1;
    }
    at
}

fn match_key_colon_prefix(bytes: &[u8], key_quoted: &[u8]) -> Option<usize> {
    // Call sites invoke right after finding key_quoted at offset 0 of slice.
    let after_key = key_quoted.len();
    let colon = skip_ws(bytes, after_key);
    if bytes.get(colon) != Some(&b':') {
        return None;
    }
    Some(skip_ws(bytes, colon + 1))
}

fn contains_key_value_quoted(bytes: &[u8], key_quoted: &[u8], val_quoted: &[u8]) -> bool {
    let mut from = 0usize;
    while let Some(rel) = bytes[from..]
        .windows(key_quoted.len())
        .position(|w| w == key_quoted)
    {
        let start = from + rel;
        if let Some(val_at) = match_key_colon_prefix(&bytes[start..], key_quoted)
            && bytes[start + val_at..].starts_with(val_quoted)
        {
            return true;
        }
        from = start + 1;
    }
    false
}

fn has_tools_array_with_object(bytes: &[u8]) -> bool {
    let key = b"\"tools\"";
    let mut from = 0usize;
    while let Some(rel) = bytes[from..].windows(key.len()).position(|w| w == key) {
        let start = from + rel;
        if let Some(rel_val) = match_key_colon_prefix(&bytes[start..], key) {
            let at = start + rel_val;
            if bytes.get(at) == Some(&b'[') {
                let inside = skip_ws(bytes, at + 1);
                if bytes.get(inside) == Some(&b'{') {
                    return true;
                }
            }
        }
        from = start + 1;
    }
    false
}

fn has_thinking_enabled(bytes: &[u8]) -> bool {
    let outer = b"\"thinking\"";
    let inner = b"\"type\"";
    let enabled = b"\"enabled\"";
    let mut from = 0usize;
    while let Some(rel) = bytes[from..].windows(outer.len()).position(|w| w == outer) {
        let start = from + rel;
        if let Some(rel_val) = match_key_colon_prefix(&bytes[start..], outer) {
            let at = start + rel_val;
            if bytes.get(at) == Some(&b'{') {
                let key_at = skip_ws(bytes, at + 1);
                if bytes[key_at..].starts_with(inner)
                    && let Some(val_rel) = match_key_colon_prefix(&bytes[key_at..], inner)
                    && bytes[key_at + val_rel..].starts_with(enabled)
                {
                    return true;
                }
            }
        }
        from = start + 1;
    }
    false
}

/// The integer after the first `"max_tokens":` a number follows, when a JSON delimiter follows it or the body has `ended`. That first number decides: a cut or fractional one is never passed over for a later match.
fn extract_max_tokens(bytes: &[u8], ended: bool) -> Option<u64> {
    let key = b"\"max_tokens\"";
    let mut from = 0usize;
    while let Some(rel) = bytes[from..].windows(key.len()).position(|w| w == key) {
        let start = from + rel;
        if let Some(rel_val) = match_key_colon_prefix(&bytes[start..], key) {
            let digits_start = start + rel_val;
            let mut end = digits_start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > digits_start {
                let delim_ok = if end == bytes.len() {
                    ended
                } else {
                    matches!(
                        bytes[end],
                        b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'
                    )
                };
                if !delim_ok {
                    return None;
                }
                return std::str::from_utf8(&bytes[digits_start..end])
                    .ok()?
                    .parse()
                    .ok();
            }
        }
        from = start + 1;
    }
    None
}

async fn pump_remaining(
    mut src: BoxBody,
    head_to_send: Option<Bytes>,
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
) {
    if let Some(head) = head_to_send
        && !head.is_empty()
        && tx.send(Ok(head)).await.is_err()
    {
        return;
    }
    while let Some(res) = src.frame().await {
        match res {
            Ok(frame) => {
                if let Some(data) = frame.into_data().ok()
                    && !data.is_empty()
                    && tx.send(Ok(data)).await.is_err()
                {
                    return;
                }
            }
            Err(err) => {
                let _ = tx.send(Err(err)).await;
                return;
            }
        }
    }
}

/// Tees and inspects the opening `REQUEST_SCAN_CAP_BYTES` (or entire body when `whole_body` is
/// `true`), replaying all read bytes seamlessly ahead of unread body chunks (`scanRequestHead`).
pub async fn scan_request_head(
    mut request: RoutedRequest,
    whole_body: bool,
    inspect_bytes: Option<usize>,
    whole_body_limit_bytes: Option<usize>,
) -> RequestScan {
    let url = request.url.clone();
    let is_count_tokens = url.contains("/v1/messages/count_tokens");
    let abort = request.abort.clone();
    let headers = request.headers.clone();
    let method = request.method.clone();
    let session = request.session.clone();
    let door_scoped = request.door_scoped;

    if whole_body
        && let Some(limit) = whole_body_limit_bytes
        && declared_length(&headers).is_some_and(|len| len > limit)
    {
        let (tx, rx) = mpsc::channel(16);
        let src = std::mem::replace(&mut request.body, channel_body(rx));
        tokio::spawn(pump_remaining(src, None, tx));
        let replayed = request;
        return RequestScan {
            whole: true,
            bytes: None,
            model: None,
            too_large: true,
            head_bytes: 0,
            has_image: false,
            tools_present: false,
            thinking: false,
            max_tokens: None,
            is_count_tokens,
            replayed,
            inspect_source: Bytes::new(),
            inspect_len: inspect_bytes,
            several_cache: OnceLock::new(),
        };
    }

    let mut body = std::mem::take(&mut request.body);
    let mut head: Vec<u8> = Vec::new();
    let mut found_model: Option<TopLevelModel> = None;
    let mut ended = false;
    let mut body_error: Option<std::io::Error> = None;
    let mut decided_early = false;
    let mut too_large = false;

    while let Some(res) = body.frame().await {
        match res {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    if whole_body
                        && let Some(limit) = whole_body_limit_bytes
                        && head.len().saturating_add(data.len()) > limit
                    {
                        head.clear();
                        too_large = true;
                        decided_early = true;
                        break;
                    }
                    head.extend_from_slice(data);
                    if !whole_body {
                        if found_model.is_none() {
                            let search_end = head.len().min(REQUEST_SCAN_CAP_BYTES);
                            found_model = top_level_model(&head[..search_end]);
                        }
                        if (found_model.is_some() && head.len() >= inspect_bytes.unwrap_or(0))
                            || head.len() >= REQUEST_SCAN_CAP_BYTES
                        {
                            decided_early = true;
                            break;
                        }
                    }
                }
            }
            Err(err) => {
                body_error = Some(err);
                break;
            }
        }
    }
    if !decided_early && body_error.is_none() {
        ended = true;
    }

    if too_large {
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(pump_remaining(body, None, tx));
        let replayed = RoutedRequest {
            method,
            url,
            headers,
            body: channel_body(rx),
            abort,
            session,
            door_scoped,
        };
        return RequestScan {
            whole: true,
            bytes: None,
            model: None,
            too_large: true,
            head_bytes: 0,
            has_image: false,
            tools_present: false,
            thinking: false,
            max_tokens: None,
            is_count_tokens,
            replayed,
            inspect_source: Bytes::new(),
            inspect_len: inspect_bytes,
            several_cache: OnceLock::new(),
        };
    }

    let head_bytes_len = head.len();
    let head_buf = Bytes::from(head);
    if found_model.is_none() {
        let search_end = if whole_body {
            head_buf.len()
        } else {
            head_buf.len().min(REQUEST_SCAN_CAP_BYTES)
        };
        found_model = top_level_model(&head_buf[..search_end]);
    }

    let has_image = contains_key_value_quoted(&head_buf, b"\"type\"", b"\"image\"");
    let tools_present = has_tools_array_with_object(&head_buf);
    let thinking = has_thinking_enabled(&head_buf);
    let max_tokens = extract_max_tokens(&head_buf, ended);

    let replayed_body = if decided_early {
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(pump_remaining(body, Some(head_buf.clone()), tx));
        channel_body(rx)
    } else if let Some(err) = body_error {
        let (tx, rx) = mpsc::channel(4);
        let head_for_err = head_buf.clone();
        tokio::spawn(async move {
            if !head_for_err.is_empty() && tx.send(Ok(head_for_err)).await.is_err() {
                return;
            }
            let _ = tx.send(Err(err)).await;
        });
        channel_body(rx)
    } else {
        full_body(head_buf.clone())
    };

    let replayed = RoutedRequest {
        method,
        url,
        headers,
        body: replayed_body,
        abort,
        session,
        door_scoped,
    };

    RequestScan {
        whole: whole_body,
        bytes: whole_body.then(|| head_buf.clone()),
        model: found_model.map(|m| m.decoded),
        too_large: false,
        head_bytes: head_bytes_len,
        has_image,
        tools_present,
        thinking,
        max_tokens,
        is_count_tokens,
        replayed,
        inspect_source: head_buf,
        inspect_len: inspect_bytes,
        several_cache: OnceLock::new(),
    }
}

/// Callback fetching a lender's OAuth bearer token for a borrower identity, or saying why whether one lends could not be read.
pub type LendWebSearchFn = Arc<
    dyn Fn(&str) -> Pin<Box<dyn Future<Output = Result<Option<String>, String>> + Send>>
        + Send
        + Sync,
>;

/// Replaces `authorization` on `POST /v1/messages` Anthropic requests declaring a body within
/// [`WEB_SEARCH_BODY_CAP_BYTES`] when the body is a web-search side call (`withLentWebSearch`).
///
/// # Errors
///
/// Says why whether an identity lends its login could not be read, or that the body ran past the length it declared, whose start the scan no longer holds.
pub async fn with_lent_web_search(
    request: RoutedRequest,
    identity_id: Option<&str>,
    lend: Option<&LendWebSearchFn>,
) -> Result<RoutedRequest, String> {
    let path_only = request.url.split('?').next().unwrap_or(&request.url);
    let Some(lend_fn) = lend else {
        return Ok(request);
    };
    let Some(id) = identity_id else {
        return Ok(request);
    };
    if request.method != http::Method::POST
        || path_only != "/v1/messages"
        || request.session.provider.is_some()
        || !declared_length(&request.headers).is_some_and(|len| len <= WEB_SEARCH_BODY_CAP_BYTES)
    {
        return Ok(request);
    }

    let scanned = scan_request_head(request, true, None, Some(WEB_SEARCH_BODY_CAP_BYTES)).await;
    if scanned.too_large {
        return Err(
            "a request declared a body within the web-search read cap and then sent more"
                .to_owned(),
        );
    }
    let body_bytes = scanned.bytes.as_deref().unwrap_or(&[]);
    let body_text = String::from_utf8_lossy(body_bytes);
    let mut out = scanned.replayed;
    if is_web_search_request_body(&body_text)
        && let Some(bearer) = lend_fn(id).await?
        && let Ok(hv) = HeaderValue::from_str(&format!("Bearer {bearer}"))
    {
        out.headers.insert(AUTHORIZATION, hv);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::SessionIdentity;
    use http::{HeaderMap, Method};
    use tokio::sync::watch;

    fn mk_req(
        url: &str,
        headers: HeaderMap,
        body: BoxBody,
        provider: Option<&str>,
    ) -> RoutedRequest {
        let (_tx, abort) = watch::channel(false);
        RoutedRequest {
            method: Method::POST,
            url: url.to_owned(),
            headers,
            body,
            abort,
            session: SessionIdentity {
                provider: provider.map(ToOwned::to_owned),
                ..SessionIdentity::default()
            },
            door_scoped: false,
        }
    }

    #[tokio::test]
    async fn scan_request_head_tees_head_and_streams_remainder_intact() {
        let (tx, rx) = mpsc::channel(8);
        let head_part = Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","max_tokens": 1024, "thinking": {"type": "enabled", "budget_tokens": 100}, "tools":[{"name":"bash"}], "messages":[{"role":"user","content":[{"type": "image"}]}],"#,
        );
        let tail_padding = Bytes::from(vec![b' '; 70 * 1024]);
        let tail_end = Bytes::from_static(br#""tail":true}"#);
        let expected_len = head_part.len() + tail_padding.len() + tail_end.len();

        tokio::spawn(async move {
            let _ = tx.send(Ok(head_part)).await;
            let _ = tx.send(Ok(tail_padding)).await;
            let _ = tx.send(Ok(tail_end)).await;
        });

        let req = mk_req("/v1/messages", HeaderMap::new(), channel_body(rx), None);
        let scan = scan_request_head(req, false, Some(64 * 1024), None).await;
        assert_eq!(scan.model.as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(scan.max_tokens, Some(1024));
        assert!(scan.thinking);
        assert!(scan.tools_present);
        assert!(scan.has_image);
        assert!(!scan.has_several_model_fields());

        let replayed = scan.replayed.body.collect().await.unwrap().to_bytes();
        assert_eq!(replayed.len(), expected_len);
        assert!(replayed.ends_with(br#""tail":true}"#));
    }

    #[tokio::test]
    async fn with_lent_web_search_swaps_bearer_for_search_call_only() {
        let body = br#"{"model":"claude-haiku-4-5","tools":[{"type":"web_search_20250305"}]}"#;
        let mut h = HeaderMap::new();
        h.insert(
            http::header::CONTENT_LENGTH,
            HeaderValue::from_str(&body.len().to_string()).unwrap(),
        );
        h.insert(AUTHORIZATION, HeaderValue::from_static("Bearer borrower"));

        let lend: LendWebSearchFn = Arc::new(|id| {
            let id = id.to_owned();
            Box::pin(async move {
                if id == "unread" {
                    return Err("no listing".to_owned());
                }
                Ok((id == "id-b").then(|| "lender-tok".to_owned()))
            })
        });
        let req = mk_req("/v1/messages", h, full_body(Bytes::from_static(body)), None);
        let lent = with_lent_web_search(req, Some("id-b"), Some(&lend))
            .await
            .expect("a request");
        assert_eq!(
            lent.headers.get(AUTHORIZATION).unwrap(),
            "Bearer lender-tok"
        );
        let collected = lent.body.collect().await.unwrap().to_bytes();
        assert_eq!(collected.as_ref(), body);

        let mut headers = HeaderMap::new();
        headers.insert(http::header::CONTENT_LENGTH, HeaderValue::from(body.len()));
        let unread = mk_req(
            "/v1/messages",
            headers,
            full_body(Bytes::from_static(body)),
            None,
        );
        let refused = with_lent_web_search(unread, Some("unread"), Some(&lend)).await;
        assert_eq!(refused.err().as_deref(), Some("no listing"));
    }
}
