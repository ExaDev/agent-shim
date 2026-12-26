//! Every exchange of a capture folded into one entry per endpoint (host, method, path with its identifiers replaced), with the request and response bodies of all the samples merged into a single shape, so what a service accepts and answers can be read as a contract rather than as a list of calls.
//!
//! A shape is a JSON value whose leaves name types: `string`, `number`, `boolean`, `null`, listed together where samples disagree. A key missing from some samples carries a `?` suffix. A string is shown as its value only when it is one of a small closed set seen across several samples (a discriminator such as a `type` field), never from a single sample, so identifiers and prose never appear in a shape.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use agent_shim::cli::route::locale_compare;
use serde_json::{Map, Value};

use super::http::{Exchange, Message, redact_json};
use super::record::Direction;
use super::websocket::Kind;
use crate::js;

/// A string field is reported as an enumeration only when at least this many samples held a string there...
const ENUM_MIN_SAMPLES: usize = 3;
/// ...with at least two and no more than this many distinct values: a value that never varies is as likely an identifier or a setting as a discriminator, and past the upper bound the field is free text or an identifier.
const ENUM_MIN_DISTINCT: usize = 2;
const ENUM_MAX_DISTINCT: usize = 8;

/// Whether a value looks like a lower-case token (`message`, `claude_code`, `claude-opus-4-7`): not a timestamp, number, address or identifier.
fn enum_value(value: &str) -> bool {
    value.len() <= 32
        && value.starts_with(|c: char| c.is_ascii_lowercase())
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.:/-".contains(c))
}

/// Header names left out of an endpoint's request header list: transport and credential noise that says nothing about the contract.
const NOISE_HEADERS: [&str; 13] = [
    "host",
    "connection",
    "accept-encoding",
    "accept",
    "user-agent",
    "content-length",
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-api-key",
    "transfer-encoding",
    "accept-language",
    "sec-fetch-mode",
];

/// Headers whose values are part of the contract, kept with their values.
const VALUED_HEADERS: [&str; 4] = [
    "anthropic-beta",
    "anthropic-version",
    "anthropic-client-platform",
    "content-type",
];

/// An object with more keys than this, in any one sample, is a map keyed by names (a feature flag table runs to hundreds) rather than a fixed record, and is shown as one entry whose key is `<key>`. The widest fixed records a capture of these services held had about a hundred keys, so the bound sits above them: collapsing a record would hide its fields.
const MAP_MIN_KEYS: usize = 200;

fn is_uuid(segment: &str) -> bool {
    segment.len() == 36
        && segment.char_indices().all(|(at, c)| {
            if matches!(at, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// The prefix of an identifier such as `session_01X1jsRxbPvFw1yyDtFnVw39`. An identifier always holds a digit, which is what tells it from a long route word such as `environment_providers`.
fn prefixed_id(segment: &str) -> Option<String> {
    let (prefix, rest) = segment.split_once('_')?;
    let matches = !prefix.is_empty()
        && prefix.chars().all(|c| c.is_ascii_alphabetic())
        && rest.len() >= 16
        && rest.chars().all(|c| c.is_ascii_alphanumeric())
        && rest.chars().any(|c| c.is_ascii_digit());
    matches.then(|| prefix.to_lowercase())
}

fn long_token(segment: &str) -> bool {
    segment.len() >= 20
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && segment.chars().any(|c| c.is_ascii_digit())
}

/// An object key that is an identifier (an organisation uuid keying a settings map) becomes a placeholder, so two accounts' shapes agree and no identifier reaches a shape.
fn normalise_key(key: &str) -> String {
    if is_uuid(key) {
        "{uuid}".to_owned()
    } else if let Some(prefix) = prefixed_id(key) {
        format!("{{{prefix}_id}}")
    } else {
        key.to_owned()
    }
}

fn utf16_order(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// The first `code/repos/<owner>/<repository>` of a path with the two names replaced: they are data, not route.
fn repository_route(path: &str) -> String {
    const ROUTE: &str = "/code/repos/";
    for (at, _) in path.match_indices(ROUTE) {
        let rest = &path[at + ROUTE.len()..];
        let mut names = rest.splitn(3, '/');
        let (Some(owner), Some(repository)) = (names.next(), names.next()) else {
            continue;
        };
        if owner.is_empty() || repository.is_empty() {
            continue;
        }
        let tail = &rest[owner.len() + 1 + repository.len()..];
        return format!("{}{ROUTE}{{owner}}/{{repo}}{tail}", &path[..at]);
    }
    path.to_owned()
}

/// The path of a request target with each identifier replaced by a placeholder naming its kind, and the query parameter names it carried.
pub fn normalise_target(target: &str) -> (String, Vec<String>) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut names: Vec<String> = query
        .split('&')
        .map(|pair| pair.split('=').next().unwrap_or_default())
        .filter(|name| !name.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect();
    names.sort_by(|left, right| utf16_order(left, right));
    let segments: Vec<&str> = path.split('/').collect();
    let normalised = segments
        .iter()
        .enumerate()
        .map(|(index, &segment)| {
            if is_uuid(segment) {
                "{uuid}".to_owned()
            } else if let Some(prefix) = prefixed_id(segment) {
                format!("{{{prefix}_id}}")
            } else if long_token(segment) {
                "{id}".to_owned()
            } else if index > 0 && segments.get(index + 1) == Some(&"download") {
                // A segment before an action is the name of a collection member (`skills/{name}/download`), not a fixed part of the route.
                "{name}".to_owned()
            } else {
                segment.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    (repository_route(&normalised), names)
}

/// Everything seen at one position of a shape: leaf types, string values, and the objects and array elements merged beneath it.
#[derive(Default)]
struct Accumulator {
    leaves: BTreeSet<&'static str>,
    strings: BTreeSet<String>,
    string_samples: usize,
    samples: usize,
    fields: BTreeMap<String, Accumulator>,
    objects: usize,
    /// The merged values of every key of the objects that were maps, replacing their per-key fields in the shape.
    map_values: Option<Box<Accumulator>>,
    array: Option<Box<Accumulator>>,
}

impl Accumulator {
    /// Adds one JSON value to the accumulator for its position.
    fn observe(&mut self, value: &Value) {
        self.samples += 1;
        match value {
            Value::Array(items) => {
                let elements = self.array.get_or_insert_default();
                for item in items {
                    elements.observe(item);
                }
            }
            Value::Object(object) => {
                self.objects += 1;
                if object.len() > MAP_MIN_KEYS {
                    let values = self.map_values.get_or_insert_default();
                    for (_, entry) in js::entries(object) {
                        values.observe(entry);
                    }
                    return;
                }
                for (key, entry) in js::entries(object) {
                    self.fields
                        .entry(normalise_key(key))
                        .or_default()
                        .observe(entry);
                }
            }
            Value::String(text) => {
                self.leaves.insert("string");
                self.string_samples += 1;
                self.strings.insert(text.clone());
            }
            Value::Number(_) => {
                self.leaves.insert("number");
            }
            Value::Bool(_) => {
                self.leaves.insert("boolean");
            }
            Value::Null => {
                self.leaves.insert("null");
            }
        }
    }

    fn string_leaf(&self) -> String {
        let distinct = self.strings.len();
        if self.string_samples >= ENUM_MIN_SAMPLES
            && (ENUM_MIN_DISTINCT..=ENUM_MAX_DISTINCT).contains(&distinct)
            && self.strings.iter().all(|value| enum_value(value))
        {
            return self
                .strings
                .iter()
                .map(|value| js::stringify(&Value::from(value.as_str())))
                .collect::<Vec<_>>()
                .join("|");
        }
        "string".to_owned()
    }

    /// The accumulator as a shape: objects as objects (optional keys marked `?`), arrays as one-element arrays of the merged element, leaves as type names.
    fn render(&self) -> Value {
        let mut alternatives: Vec<Value> = self
            .leaves
            .iter()
            .map(|&leaf| {
                if leaf == "string" {
                    Value::from(self.string_leaf())
                } else {
                    Value::from(leaf)
                }
            })
            .collect();
        if let Some(elements) = &self.array {
            alternatives.push(Value::Array(vec![elements.render()]));
        }
        if let Some(values) = &self.map_values {
            alternatives.push(Value::Object(Map::from_iter([(
                "<key>".to_owned(),
                values.render(),
            )])));
        }
        if !self.fields.is_empty() {
            let mut fields: Vec<(&String, &Self)> = self.fields.iter().collect();
            fields.sort_by(|(left, _), (right, _)| locale_compare(left, right));
            alternatives.push(Value::Object(
                fields
                    .into_iter()
                    .map(|(key, field)| {
                        let optional = if field.samples < self.objects {
                            "?"
                        } else {
                            ""
                        };
                        (format!("{key}{optional}"), field.render())
                    })
                    .collect(),
            ));
        }
        match alternatives.len() {
            0 => Value::from("unknown"),
            1 => alternatives.remove(0),
            _ => Value::Array(alternatives),
        }
    }

    fn shape(&self) -> Option<Value> {
        (self.samples > 0).then(|| self.render())
    }
}

type Headers = BTreeMap<String, BTreeSet<String>>;

#[derive(Default)]
struct ResponseSamples {
    count: usize,
    headers: Headers,
    body: Accumulator,
    non_json: BTreeSet<&'static str>,
}

struct Group {
    direction: Direction,
    kind: String,
    count: usize,
    body: Accumulator,
}

#[derive(Default)]
struct Endpoint {
    samples: usize,
    query: BTreeSet<String>,
    request_headers: Headers,
    request_body: Accumulator,
    request_bodies: usize,
    responses: BTreeMap<String, ResponseSamples>,
    /// In the order each group was first seen.
    websocket: Vec<Group>,
}

/// One endpoint's merged observations.
pub struct Summary {
    pub host: String,
    pub method: String,
    pub path: String,
    pub samples: usize,
    pub query: Vec<String>,
    pub request_headers: Vec<(String, Vec<String>)>,
    pub request: Option<Value>,
    pub responses: Vec<Response>,
    /// For an upgraded WebSocket connection: each message group, named by direction and `kind` or `type` discriminator.
    pub websocket: Vec<Socket>,
}

pub struct Response {
    pub status: String,
    pub samples: usize,
    pub body: Option<Value>,
    /// Content kinds of bodies that were not JSON (`text`, `binary`, `event-stream`).
    pub non_json: Vec<&'static str>,
}

pub struct Socket {
    pub direction: Direction,
    pub kind: String,
    pub samples: usize,
    pub body: Option<Value>,
}

fn header_names(message: &Message, into: &mut Headers) {
    for (name, value) in &message.headers {
        if NOISE_HEADERS.contains(&name.as_str()) {
            continue;
        }
        let values = into.entry(name.clone()).or_default();
        if VALUED_HEADERS.contains(&name.as_str()) {
            values.insert(
                value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
            );
        }
    }
}

/// A body as JSON, or the label of the kind of content it is when it is not.
enum Content {
    Json(Value),
    Other(&'static str),
}

/// An incomplete or undecodable body is a label, never a guess.
fn content(message: &Message) -> Result<Option<Content>, String> {
    if message.body.is_empty() && message.complete {
        return Ok(None);
    }
    if !message.complete {
        return Ok(Some(Content::Other("incomplete")));
    }
    let bytes = message.content()?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(Some(Content::Other("binary")));
    };
    if message
        .header("content-type")
        .is_some_and(|value| value.contains("text/event-stream"))
    {
        return Ok(Some(Content::Other("event-stream")));
    }
    Ok(Some(match serde_json::from_str::<Value>(text) {
        Ok(json) => Content::Json(redact_json(&json)),
        Err(_) => Content::Other("text"),
    }))
}

fn websocket_groups(exchange: &Exchange, endpoint: &mut Endpoint) -> Result<(), String> {
    let Some(tail) = exchange.websocket_tail() else {
        return Ok(());
    };
    for (direction, messages, _) in exchange.frames(tail)? {
        for message in messages {
            let mut kind = message.kind.as_str().to_owned();
            let mut json = None;
            if message.kind == Kind::Text {
                json = serde_json::from_str::<Value>(&String::from_utf8_lossy(&message.payload))
                    .ok()
                    .map(|value| redact_json(&value));
                if let Some(Value::Object(object)) = &json {
                    let named = |name: &str| object.get(name).and_then(Value::as_str);
                    if let Some(discriminator) = named("kind").or_else(|| named("type")) {
                        kind = format!("text:{discriminator}");
                    }
                }
            }
            let held = endpoint
                .websocket
                .iter()
                .position(|group| group.direction == direction && group.kind == kind);
            let at = held.unwrap_or_else(|| {
                endpoint.websocket.push(Group {
                    direction,
                    kind,
                    count: 0,
                    body: Accumulator::default(),
                });
                endpoint.websocket.len() - 1
            });
            let group = &mut endpoint.websocket[at];
            group.count += 1;
            if let Some(json) = json {
                group.body.observe(&json);
            }
        }
    }
    Ok(())
}

fn headers_of(headers: Headers) -> Vec<(String, Vec<String>)> {
    let mut named: Vec<(String, Vec<String>)> = headers
        .into_iter()
        .map(|(name, values)| {
            let mut values: Vec<String> = values.into_iter().collect();
            values.sort_by(|left, right| utf16_order(left, right));
            (name, values)
        })
        .collect();
    named.sort_by(|(left, _), (right, _)| locale_compare(left, right));
    named
}

/// The exchanges of a capture as one summary per host, method and normalised path, ordered by host, path, then method.
pub fn summarise(exchanges: &[Exchange]) -> Result<Vec<Summary>, String> {
    let mut endpoints: Vec<((String, String, String), Endpoint)> = Vec::new();
    for exchange in exchanges {
        let mut words = exchange.request.start_line.split(' ');
        let method = words.next().unwrap_or_default();
        let (path, query) = normalise_target(words.next().unwrap_or_default());
        let key = (exchange.host.clone(), path, method.to_owned());
        let at = endpoints
            .iter()
            .position(|(held, _)| *held == key)
            .unwrap_or_else(|| {
                endpoints.push((key, Endpoint::default()));
                endpoints.len() - 1
            });
        let endpoint = &mut endpoints[at].1;
        endpoint.samples += 1;
        endpoint.query.extend(query);
        header_names(&exchange.request, &mut endpoint.request_headers);
        if let Some(body) = content(&exchange.request)? {
            endpoint.request_bodies += 1;
            if let Content::Json(json) = body {
                endpoint.request_body.observe(&json);
            }
        }
        if let Some(response) = &exchange.response {
            let status = response.start_line.split(' ').nth(1).unwrap_or_default();
            let samples = endpoint.responses.entry(status.to_owned()).or_default();
            samples.count += 1;
            header_names(response, &mut samples.headers);
            match content(response)? {
                Some(Content::Json(json)) => samples.body.observe(&json),
                Some(Content::Other(label)) => {
                    samples.non_json.insert(label);
                }
                None => {}
            }
        }
        websocket_groups(exchange, endpoint)?;
    }
    endpoints.sort_by(|(left, _), (right, _)| {
        locale_compare(&left.0, &right.0)
            .then_with(|| locale_compare(&left.1, &right.1))
            .then_with(|| locale_compare(&left.2, &right.2))
    });
    Ok(endpoints
        .into_iter()
        .map(|((host, path, method), endpoint)| {
            let mut query: Vec<String> = endpoint.query.into_iter().collect();
            query.sort_by(|left, right| utf16_order(left, right));
            let mut responses: Vec<Response> = endpoint
                .responses
                .into_iter()
                .map(|(status, samples)| Response {
                    status,
                    samples: samples.count,
                    body: samples.body.shape(),
                    non_json: samples.non_json.into_iter().collect(),
                })
                .collect();
            responses.sort_by(|left, right| locale_compare(&left.status, &right.status));
            Summary {
                host,
                method,
                path,
                samples: endpoint.samples,
                query,
                request_headers: headers_of(endpoint.request_headers),
                // A body that was never JSON still says the request has one.
                request: (endpoint.request_bodies > 0).then(|| endpoint.request_body.render()),
                responses,
                websocket: endpoint
                    .websocket
                    .into_iter()
                    .map(|group| Socket {
                        direction: group.direction,
                        kind: group.kind,
                        samples: group.count,
                        body: group.body.shape(),
                    })
                    .collect(),
            }
        })
        .collect())
}

/// The summaries as text: one block per endpoint, request and response shapes as single-line JSON.
pub fn render(summaries: &[Summary]) -> String {
    let shape = |body: &Option<Value>| {
        body.as_ref()
            .map_or_else(|| "(no JSON body)".to_owned(), js::stringify)
    };
    summaries
        .iter()
        .map(|summary| {
            let plural = if summary.samples == 1 { "" } else { "s" };
            let mut lines = vec![format!(
                "## {} {}{}  ({} sample{plural})",
                summary.method, summary.host, summary.path, summary.samples
            )];
            if !summary.query.is_empty() {
                lines.push(format!("query: {}", summary.query.join(", ")));
            }
            let headers: Vec<String> = summary
                .request_headers
                .iter()
                .map(|(name, values)| {
                    if values.is_empty() {
                        name.clone()
                    } else {
                        format!("{name}={}", values.join("|"))
                    }
                })
                .collect();
            if !headers.is_empty() {
                lines.push(format!("request headers: {}", headers.join(", ")));
            }
            if let Some(request) = &summary.request {
                lines.push(format!("request: {}", js::stringify(request)));
            }
            for response in &summary.responses {
                let non_json = if response.non_json.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", response.non_json.join(", "))
                };
                lines.push(format!(
                    "response {} ({}): {}{non_json}",
                    response.status,
                    response.samples,
                    shape(&response.body)
                ));
            }
            for group in &summary.websocket {
                let mark = match group.direction {
                    Direction::ClientToServer => ">",
                    Direction::ServerToClient => "<",
                };
                lines.push(format!(
                    "ws {mark} {} ({}): {}",
                    group.kind,
                    group.samples,
                    shape(&group.body)
                ));
            }
            lines.join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn message(start_line: &str, headers: &[(&str, &str)], body: &[u8]) -> Message {
        Message {
            start_line: start_line.to_owned(),
            headers: headers
                .iter()
                .map(|&(n, v)| (n.to_owned(), v.to_owned()))
                .collect(),
            body: body.to_vec(),
            complete: true,
        }
    }

    fn exchange(
        request: &str,
        sent: Option<Value>,
        status: u16,
        answered: Option<Value>,
    ) -> Exchange {
        let bytes = |value: Option<Value>| {
            value
                .map(|v| v.to_string().into_bytes())
                .unwrap_or_default()
        };
        let json_type = [("content-type", "application/json")];
        Exchange {
            conn: 1,
            host: "api.example.test".to_owned(),
            request: message(request, &json_type, &bytes(sent)),
            response: Some(message(
                &format!("HTTP/1.1 {status} X"),
                &json_type,
                &bytes(answered),
            )),
            tail: None,
        }
    }

    fn only(exchanges: &[Exchange]) -> Summary {
        let mut summaries = summarise(exchanges).unwrap();
        assert_eq!(summaries.len(), 1);
        summaries.remove(0)
    }

    fn body(exchanges: &[Exchange]) -> Value {
        only(exchanges).responses.remove(0).body.unwrap()
    }

    #[test]
    fn identifiers_in_a_target_become_placeholders_and_query_names_are_listed_once() {
        let target = "/api/oauth/organizations/0b9a3c1e-5d52-4b7e-9c11-2f0a8d6e4a77/code/sessions/session_01X1jsRxbPvFw1yyDtFnVw39/token/AbCdEfGh1jKlMnOpQr5tUv?b=1&a=2&b=3";
        assert_eq!(
            normalise_target(target),
            (
                "/api/oauth/organizations/{uuid}/code/sessions/{session_id}/token/{id}".to_owned(),
                vec!["a".to_owned(), "b".to_owned()]
            )
        );
        assert_eq!(
            normalise_target("/api/orgs/skills/docx/download").0,
            "/api/orgs/skills/{name}/download"
        );
        assert_eq!(
            normalise_target("/v1/environment_providers?limit=1").0,
            "/v1/environment_providers"
        );
        assert_eq!(
            normalise_target("/o/code/repos/some-owner/some-repo/x").0,
            "/o/code/repos/{owner}/{repo}/x"
        );
    }

    #[test]
    fn samples_of_an_endpoint_merge_into_one_shape_with_optional_keys_and_joined_types() {
        let summary = only(&[
            exchange(
                "POST /v1/things HTTP/1.1",
                Some(json!({"a": 1, "b": "x"})),
                200,
                Some(json!({"id": "i1", "ok": true})),
            ),
            exchange(
                "POST /v1/things HTTP/1.1",
                Some(json!({"a": "s"})),
                200,
                Some(json!({"id": "i2", "ok": false, "note": null})),
            ),
        ]);
        assert_eq!(summary.samples, 2);
        assert_eq!(
            summary.request,
            Some(json!({"a": ["number", "string"], "b?": "string"}))
        );
        assert_eq!(
            summary.responses[0].body,
            Some(json!({"id": "string", "note?": "null", "ok": "boolean"}))
        );
        let events = [exchange(
            "POST /e HTTP/1.1",
            None,
            200,
            Some(json!({"events": [{"type": "a", "x": 1}, {"type": "b", "y": true}], "list": []})),
        )];
        assert_eq!(
            body(&events),
            json!({"events": [{"type": "string", "x?": "number", "y?": "boolean"}], "list": ["unknown"]})
        );
    }

    #[test]
    fn a_string_is_enumerated_only_over_several_samples_of_a_small_closed_set() {
        let answer =
            |value: &str| exchange("GET /s HTTP/1.1", None, 200, Some(json!({"type": value})));
        assert_eq!(body(&[answer("message")]), json!({"type": "string"}));
        assert_eq!(
            body(&[answer("message"), answer("error"), answer("error")]),
            json!({"type": "\"error\"|\"message\""})
        );
        assert_eq!(
            body(&[answer("same"), answer("same"), answer("same")]),
            json!({"type": "string"})
        );
        assert_eq!(
            body(&[answer("A@b.test"), answer("c@d.test"), answer("c@d.test")]),
            json!({"type": "string"})
        );
    }

    #[test]
    fn identifier_keys_credential_fields_and_wide_maps_do_not_reach_a_shape() {
        let keyed = |key: &str| exchange("GET /m HTTP/1.1", None, 200, Some(json!({ key: true })));
        assert_eq!(
            body(&[
                keyed("0b9a3c1e-5d52-4b7e-9c11-2f0a8d6e4a77"),
                keyed("1c8b4d2f-6e63-4c8f-8d22-3a1b9e7f5b88")
            ]),
            json!({"{uuid}": "boolean"})
        );
        let secrets = only(&[exchange(
            "POST /t HTTP/1.1",
            Some(json!({"refresh_token": "made-up-value"})),
            200,
            Some(json!({"access_token": "also-made-up"})),
        )]);
        assert!(!render(&[secrets]).contains("made-up"));
        let flags = |from: usize| {
            let features: Map<String, Value> = (from..from + 250)
                .map(|i| (format!("flag_{i}"), json!({"on": true, "value": i})))
                .collect();
            exchange(
                "POST /eval HTTP/1.1",
                None,
                200,
                Some(json!({"features": features})),
            )
        };
        assert_eq!(
            body(&[flags(0), flags(250)]),
            json!({"features": {"<key>": {"on": "boolean", "value": "number"}}})
        );
    }

    #[test]
    fn statuses_and_hosts_stay_apart_and_the_text_says_what_each_endpoint_took() {
        let summary = only(&[
            exchange(
                "GET /r?x=1 HTTP/1.1",
                None,
                404,
                Some(json!({"error": "no"})),
            ),
            exchange("GET /r HTTP/1.1", None, 200, Some(json!({}))),
        ]);
        let statuses: Vec<&str> = summary
            .responses
            .iter()
            .map(|r| r.status.as_str())
            .collect();
        assert_eq!(statuses, ["200", "404"]);
        let mut other = exchange("GET /t HTTP/1.1", None, 200, None);
        other.host = "a.example.test".to_owned();
        other.request.headers = [
            ("anthropic-beta", "b-1"),
            ("x-custom", "1"),
            ("authorization", "x"),
            ("user-agent", "u"),
        ]
        .iter()
        .map(|&(n, v)| (n.to_owned(), v.to_owned()))
        .collect();
        other.response = Some(message(
            "HTTP/1.1 200 OK",
            &[("content-type", "text/plain")],
            b"plain words",
        ));
        let text = render(
            &summarise(&[
                exchange(
                    "POST /v1/things?x=1 HTTP/1.1",
                    Some(json!({"a": 1})),
                    200,
                    Some(json!({"ok": true})),
                ),
                other,
            ])
            .unwrap(),
        );
        assert_eq!(
            text,
            "## GET a.example.test/t  (1 sample)\nrequest headers: anthropic-beta=b-1, x-custom\nresponse 200 (1): (no JSON body) [text]\n\n## POST api.example.test/v1/things  (1 sample)\nquery: x\nrequest headers: content-type=application/json\nrequest: {\"a\":\"number\"}\nresponse 200 (1): {\"ok\":\"boolean\"}"
        );
    }

    #[test]
    fn websocket_messages_are_grouped_by_direction_and_discriminator() {
        use crate::capture::http::decode_exchanges;
        use crate::capture::record::tests::records;
        use crate::capture::websocket::tests::text;

        let server = [
            b"HTTP/1.1 101 Switching Protocols\r\n\r\n".to_vec(),
            text(r#"{"kind":"roster","agents":[]}"#),
            text(r#"{"kind":"ctrl","ver":"v1"}"#),
            text(r#"{"kind":"roster","agents":[{"id":"a"}]}"#),
        ]
        .concat();
        let exchanges = decode_exchanges(&records(&[
            (
                1,
                Direction::ClientToServer,
                b"GET /sync HTTP/1.1\r\nUpgrade: websocket\r\n\r\n",
            ),
            (1, Direction::ServerToClient, &server),
        ]))
        .unwrap();
        let summary = only(&exchanges);
        let groups: Vec<(&str, usize)> = summary
            .websocket
            .iter()
            .map(|g| (g.kind.as_str(), g.samples))
            .collect();
        assert_eq!(groups, [("text:roster", 2), ("text:ctrl", 1)]);
        assert_eq!(
            summary.websocket[0].body,
            Some(json!({"agents": [{"id": "string"}], "kind": "string"}))
        );
    }
}
