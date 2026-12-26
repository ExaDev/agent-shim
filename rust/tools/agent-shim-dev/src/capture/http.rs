//! A SNI proxy capture back into the HTTP/1.1 exchanges each connection carried, with chunked transfer framing removed and compressed bodies decoded.
//!
//! A connection's two byte streams are rebuilt from its records, then requests and responses are read in lockstep, which is exact for HTTP/1.1 over a keep-alive connection that does not pipeline. A `101` response ends the lockstep: whatever follows is the upgraded protocol's bytes, kept on the exchange as `tail`, and [`render`] reads them as WebSocket messages when the handshake was a WebSocket upgrade. A message the capture ends in the middle of is returned with `complete` false instead of being dropped, and a trailing partial message head is ignored.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::content::decode_content;
use super::record::{Direction, Record};
use super::websocket::{Kind, Message as Frame, decode_frames, negotiation_of};
use crate::js;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// The request line or the status line, as sent.
    pub start_line: String,
    /// Header names lower-cased, values trimmed, in wire order.
    pub headers: Vec<(String, String)>,
    /// The body after transfer decoding (chunked framing removed) and before content decoding.
    pub body: Vec<u8>,
    /// False when the capture ends before the message's body does.
    pub complete: bool,
}

impl Message {
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }

    /// The body with its `content-encoding` removed.
    pub fn content(&self) -> Result<Vec<u8>, String> {
        decode_content(
            self.header("content-encoding").unwrap_or_default(),
            &self.body,
        )
    }

    /// The second word of the start line, as a number.
    fn status(&self) -> f64 {
        status_of(&self.start_line)
    }
}

/// The bytes each side sent after the handshake of an upgraded connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tail {
    pub client: Vec<u8>,
    pub server: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exchange {
    pub conn: u64,
    pub host: String,
    pub request: Message,
    /// `None` when the capture holds no response for this request.
    pub response: Option<Message>,
    /// Set when the response was `101 Switching Protocols`.
    pub tail: Option<Tail>,
}

impl Exchange {
    /// Whether the request line (method and target) contains `needle`.
    pub fn matches(&self, needle: &str) -> bool {
        self.request.start_line.contains(needle)
    }

    /// Whether the connection was upgraded and the request asked for a WebSocket.
    pub fn websocket_tail(&self) -> Option<&Tail> {
        let asked = self
            .request
            .header("upgrade")
            .is_some_and(|value| value.to_lowercase() == "websocket");
        self.tail.as_ref().filter(|_| asked)
    }

    /// The messages of each direction of an upgraded WebSocket connection, the client's first, with the bytes left over that no message holds.
    pub fn frames(&self, tail: &Tail) -> Result<[(Direction, Vec<Frame>, usize); 2], String> {
        let extensions = self
            .response
            .as_ref()
            .and_then(|response| response.header("sec-websocket-extensions"));
        let negotiation = negotiation_of(extensions)?;
        let decode = |direction, stream: &[u8]| {
            decode_frames(stream, direction, negotiation)
                .map(|decoded| (direction, decoded.messages, decoded.trailing_bytes))
        };
        Ok([
            decode(Direction::ClientToServer, &tail.client)?,
            decode(Direction::ServerToClient, &tail.server)?,
        ])
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(held, _)| held == name)
        .map(|(_, value)| value.as_str())
}

fn number(text: &str) -> f64 {
    agent_shim_core::numbers::js_number(text).unwrap_or(f64::NAN)
}

fn status_of(start_line: &str) -> f64 {
    start_line.split(' ').nth(1).map_or(f64::NAN, number)
}

fn find(stream: &[u8], needle: &[u8], offset: usize) -> Option<usize> {
    stream
        .get(offset..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|at| at + offset)
}

struct Head {
    start_line: String,
    headers: Vec<(String, String)>,
    end: usize,
}

/// Latin-1, the encoding a message head is read in: every byte is the character of the same number.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

/// The message head starting at `offset`, or `None` when the stream ends before the head does.
fn read_head(stream: &[u8], offset: usize) -> Result<Option<Head>, String> {
    let Some(head_end) = find(stream, b"\r\n\r\n", offset) else {
        return Ok(None);
    };
    let text = latin1(&stream[offset..head_end]);
    let mut lines = text.split("\r\n");
    let start_line = lines.next().unwrap_or_default().to_owned();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').ok_or_else(|| {
                format!(
                    "malformed header line without a colon: {}",
                    Value::from(line)
                )
            })?;
            Ok((name.to_lowercase(), value.trim().to_owned()))
        })
        .collect::<Result<_, String>>()?;
    Ok(Some(Head {
        start_line,
        headers,
        end: head_end + 4,
    }))
}

#[derive(Clone, Copy)]
enum Framing {
    None,
    Length(f64),
    Chunked,
    UntilClose,
}

struct Body {
    body: Vec<u8>,
    end: usize,
    complete: bool,
}

fn framing_of(headers: &[(String, String)], absent: Framing) -> Framing {
    if header(headers, "transfer-encoding")
        .is_some_and(|value| value.to_lowercase().contains("chunked"))
    {
        return Framing::Chunked;
    }
    header(headers, "content-length").map_or(absent, |length| Framing::Length(number(length)))
}

/// The number at the start of a chunk's size line, read as `Number.parseInt(line, 16)` reads it.
fn chunk_size(line: &str) -> Option<usize> {
    let text = line.split(';').next().unwrap_or_default().trim_start();
    let text = text.strip_prefix('+').unwrap_or(text);
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    let digits = text.bytes().take_while(u8::is_ascii_hexdigit).count();
    usize::from_str_radix(&text[..digits], 16).ok()
}

/// A chunked body: size line, data and CRLF per chunk, then the last chunk and its trailers.
fn read_chunked(stream: &[u8], offset: usize) -> Result<Body, String> {
    let mut body = Vec::new();
    let mut position = offset;
    loop {
        let Some(size_end) = find(stream, b"\r\n", position) else {
            return Ok(Body {
                body,
                end: stream.len(),
                complete: false,
            });
        };
        let line = latin1(&stream[position..size_end]);
        let size = chunk_size(&line)
            .ok_or_else(|| format!("malformed chunk size line: {}", Value::from(line.as_str())))?;
        let data_start = size_end + 2;
        if size == 0 {
            let trailers_end = find(stream, b"\r\n\r\n", size_end);
            return Ok(Body {
                body,
                end: trailers_end.map_or(stream.len(), |at| at + 4),
                complete: trailers_end.is_some(),
            });
        }
        match data_start.checked_add(size) {
            Some(data_end) if data_end + 2 <= stream.len() => {
                body.extend_from_slice(&stream[data_start..data_end]);
                position = data_end + 2;
            }
            _ => {
                body.extend_from_slice(&stream[data_start..]);
                return Ok(Body {
                    body,
                    end: stream.len(),
                    complete: false,
                });
            }
        }
    }
}

fn read_body(stream: &[u8], offset: usize, framing: Framing) -> Result<Body, String> {
    let rest = |complete| Body {
        body: stream[offset..].to_vec(),
        end: stream.len(),
        complete,
    };
    Ok(match framing {
        Framing::None => Body {
            body: Vec::new(),
            end: offset,
            complete: true,
        },
        Framing::Chunked => read_chunked(stream, offset)?,
        Framing::UntilClose => rest(true),
        Framing::Length(bytes) => {
            let end = offset as f64 + bytes;
            // A length that is no number compares false, so the message counts as cut off.
            if end >= offset as f64 && end <= stream.len() as f64 {
                let end = end as usize;
                Body {
                    body: stream[offset..end].to_vec(),
                    end,
                    complete: true,
                }
            } else {
                rest(false)
            }
        }
    })
}

/// A response has no body after a HEAD request or a 1xx, 204 or 304 status, whatever its headers say; with no length it runs to the end of the connection.
fn response_framing(request: &Message, status: f64, headers: &[(String, String)]) -> Framing {
    let method = request.start_line.split(' ').next().unwrap_or_default();
    if method == "HEAD" || status < 200.0 || status == 204.0 || status == 304.0 {
        return Framing::None;
    }
    framing_of(headers, Framing::UntilClose)
}

/// The exchanges of one connection, requests and responses in lockstep.
fn read_exchanges(
    conn: u64,
    host: &str,
    client: &[u8],
    server: &[u8],
    exchanges: &mut Vec<Exchange>,
) -> Result<(), String> {
    let mut client_offset = 0;
    let mut server_offset = 0;
    while let Some(head) = read_head(client, client_offset)? {
        let body = read_body(client, head.end, framing_of(&head.headers, Framing::None))?;
        client_offset = body.end;
        let request = Message {
            start_line: head.start_line,
            headers: head.headers,
            body: body.body,
            complete: body.complete,
        };
        let mut response = None;
        while let Some(head) = read_head(server, server_offset)? {
            let status = status_of(&head.start_line);
            let framing = response_framing(&request, status, &head.headers);
            let body = read_body(server, head.end, framing)?;
            server_offset = body.end;
            if status >= 200.0 || status == 101.0 {
                response = Some(Message {
                    start_line: head.start_line,
                    headers: head.headers,
                    body: body.body,
                    complete: body.complete,
                });
                break;
            }
        }
        let upgraded = response.as_ref().is_some_and(|r| r.status() == 101.0);
        let tail = upgraded.then(|| Tail {
            client: client[client_offset..].to_vec(),
            server: server[server_offset..].to_vec(),
        });
        let goes_on =
            !upgraded && request.complete && response.as_ref().is_some_and(|r| r.complete);
        exchanges.push(Exchange {
            conn,
            host: host.to_owned(),
            request,
            response,
            tail,
        });
        if !goes_on {
            break;
        }
    }
    Ok(())
}

/// Every exchange of every connection in the capture, ordered by connection then by position on the connection.
pub fn decode_exchanges(records: &[Record]) -> Result<Vec<Exchange>, String> {
    let mut streams: BTreeMap<u64, (&str, Vec<u8>, Vec<u8>)> = BTreeMap::new();
    for record in records {
        let entry = streams
            .entry(record.conn)
            .or_insert_with(|| (&record.host, Vec::new(), Vec::new()));
        match record.dir {
            Direction::ClientToServer => entry.1.extend_from_slice(&record.bytes),
            Direction::ServerToClient => entry.2.extend_from_slice(&record.bytes),
        }
    }
    let mut exchanges = Vec::new();
    for (conn, (host, client, server)) in streams {
        read_exchanges(conn, host, &client, &server, &mut exchanges)?;
    }
    Ok(exchanges)
}

/// Header names whose values are credentials, printed as `<redacted>`.
const REDACTED_HEADERS: [&str; 5] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
];

/// Whether an object key names a credential: OAuth token responses, API keys and the like.
fn secret_key(key: &str) -> bool {
    let key = key.to_lowercase();
    [
        "token",
        "secret",
        "password",
        "credential",
        "apikey",
        "api_key",
        "api-key",
        "authorization",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

/// The value with every string under a credential-named key replaced by a placeholder naming only its length.
pub fn redact_json(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(redact_json).collect(),
        Value::Object(object) => Value::Object(
            js::entries(object)
                .into_iter()
                .map(|(key, entry)| {
                    let shown = match entry {
                        Value::String(text) if secret_key(key) => {
                            Value::from(format!("<redacted {} chars>", js::length(text)))
                        }
                        other => redact_json(other),
                    };
                    (key.clone(), shown)
                })
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

/// Longest string a shape keeps verbatim: short strings in a JSON body are enum-like discriminators (`"type": "text"`) and worth reading, longer ones are identifiers or prose.
const SHAPE_LITERAL_MAX_CHARS: usize = 24;

/// The structure of a JSON value: keys and value types, arrays reduced to their first element, short strings kept verbatim (null stays null).
pub fn shape_of(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.first().map(shape_of).into_iter().collect(),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, entry)| (key.clone(), shape_of(entry)))
                .collect(),
        ),
        Value::String(text) if js::length(text) <= SHAPE_LITERAL_MAX_CHARS => value.clone(),
        Value::String(_) => Value::from("string"),
        Value::Null => Value::Null,
        Value::Bool(_) => Value::from("boolean"),
        Value::Number(_) => Value::from("number"),
    }
}

/// Text that may be JSON: redacted (and reduced to its structure under `shape`) when it is, and otherwise itself, or only its length under `shape`.
fn render_text(text: &str, shape: bool) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(json) => {
            let redacted = redact_json(&json);
            js::stringify(&if shape { shape_of(&redacted) } else { redacted })
        }
        Err(_) if shape => format!("(text, {} chars)", js::length(text)),
        Err(_) => text.to_owned(),
    }
}

fn render_message(
    message: &Message,
    mark: char,
    shape: bool,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    lines.push(format!("{mark} {}", message.start_line));
    for (name, value) in &message.headers {
        let shown = if REDACTED_HEADERS.contains(&name.as_str()) {
            "<redacted>"
        } else {
            value
        };
        lines.push(format!("{mark} {name}: {shown}"));
    }
    if !message.complete {
        lines.push(format!(
            "(incomplete: {} bytes captured, not decoded)",
            message.body.len()
        ));
    } else if !message.body.is_empty() {
        let content = message.content()?;
        lines.push(match std::str::from_utf8(&content) {
            Ok(text) => render_text(text, shape),
            Err(_) => format!("(binary, {} bytes)", content.len()),
        });
    }
    Ok(())
}

/// A WebSocket payload as text: JSON redacted, other text verbatim, binary and control payloads by size.
fn render_payload(frame: &Frame, shape: bool) -> String {
    if frame.kind == Kind::Close {
        return match frame.payload.split_first_chunk::<2>() {
            Some((code, reason)) => format!(
                "{} {}",
                u16::from_be_bytes(*code),
                String::from_utf8_lossy(reason)
            ),
            None => "(no status)".to_owned(),
        };
    }
    match std::str::from_utf8(&frame.payload) {
        Ok(text) if frame.kind != Kind::Binary => render_text(text, shape),
        _ => format!("(binary, {} bytes)", frame.payload.len()),
    }
}

/// One exchange as text: request lines marked `>`, response lines marked `<`, bodies below their headers, then the messages of an upgraded WebSocket connection, each direction in its own order (the capture holds no ordering between the two), client messages marked `ws >` and server ones `ws <`.
pub fn render(exchange: &Exchange, shape: bool) -> Result<String, String> {
    let upgraded = if exchange.tail.is_some() {
        " (upgraded)"
    } else {
        ""
    };
    let mut lines = vec![format!(
        "=== conn {} {}{upgraded}",
        exchange.conn, exchange.host
    )];
    render_message(&exchange.request, '>', shape, &mut lines)?;
    match &exchange.response {
        Some(response) => render_message(response, '<', shape, &mut lines)?,
        None => lines.push("< (no response captured)".to_owned()),
    }
    if let Some(tail) = exchange.websocket_tail() {
        for (direction, messages, trailing) in exchange.frames(tail)? {
            let mark = match direction {
                Direction::ClientToServer => "ws >",
                Direction::ServerToClient => "ws <",
            };
            for message in &messages {
                lines.push(format!(
                    "{mark} {} {}",
                    message.kind.as_str(),
                    render_payload(message, shape)
                ));
            }
            if trailing > 0 {
                lines.push(format!(
                    "{mark} (incomplete: {trailing} bytes captured, not decoded)"
                ));
            }
        }
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::capture::record::tests::records;
    use crate::capture::websocket::tests::{compressor, deflated, frame, text};

    const UP: Direction = Direction::ClientToServer;
    const DOWN: Direction = Direction::ServerToClient;

    fn decode(pieces: &[(u64, Direction, &[u8])]) -> Vec<Exchange> {
        decode_exchanges(&records(pieces)).unwrap()
    }

    fn only(pieces: &[(u64, Direction, &[u8])]) -> Exchange {
        let mut exchanges = decode(pieces);
        assert_eq!(exchanges.len(), 1);
        exchanges.remove(0)
    }

    fn body(message: Option<&Message>) -> String {
        String::from_utf8_lossy(&message.unwrap().body).into_owned()
    }

    #[test]
    fn a_request_split_across_records_pairs_with_its_response() {
        let wire = b"POST /p HTTP/1.1\r\nContent-Length: 10\r\n\r\n0123456789";
        let exchange = only(&[
            (1, UP, &wire[..12]),
            (1, UP, &wire[12..40]),
            (1, UP, &wire[40..]),
            (
                1,
                DOWN,
                b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok",
            ),
        ]);
        assert_eq!(exchange.request.body, b"0123456789");
        assert_eq!(body(exchange.response.as_ref()), "ok");
        assert_eq!(exchange.tail, None);
    }

    #[test]
    fn interleaved_connections_and_keep_alive_exchanges_stay_apart() {
        let exchanges = decode(&[
            (2, UP, b"GET /two HTTP/1.1\r\n\r\n"),
            (1, UP, b"GET /a HTTP/1.1\r\n\r\nGET /b HTTP/1.1\r\n\r\n"),
            (2, DOWN, b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\ntwo"),
            (1, DOWN, b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nAHTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nB"),
        ]);
        let read: Vec<(&str, String)> = exchanges
            .iter()
            .map(|e| (e.request.start_line.as_str(), body(e.response.as_ref())))
            .collect();
        assert_eq!(
            read,
            [
                ("GET /a HTTP/1.1", "A".to_owned()),
                ("GET /b HTTP/1.1", "B".to_owned()),
                ("GET /two HTTP/1.1", "two".to_owned()),
            ]
        );
    }

    #[test]
    fn chunked_framing_a_head_response_and_an_interim_response_are_read() {
        let chunked = only(&[
            (1, UP, b"GET /c HTTP/1.1\r\n\r\n"),
            (1, DOWN, b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nhello \r\n5\r\nworld\r\n0\r\n\r\n"),
        ]);
        assert_eq!(body(chunked.response.as_ref()), "hello world");
        assert!(chunked.response.unwrap().complete);
        let head = decode(&[
            (1, UP, b"HEAD /h HTTP/1.1\r\n\r\nGET /g HTTP/1.1\r\n\r\n"),
            (1, DOWN, b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi"),
        ]);
        assert_eq!(body(head[0].response.as_ref()), "");
        assert_eq!(body(head[1].response.as_ref()), "hi");
        let interim = only(&[
            (1, UP, b"POST /x HTTP/1.1\r\nContent-Length: 1\r\n\r\nz"),
            (
                1,
                DOWN,
                b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
            ),
        ]);
        assert_eq!(interim.response.unwrap().start_line, "HTTP/1.1 200 OK");
    }

    #[test]
    fn a_cut_off_an_unanswered_and_an_unterminated_message_are_told_apart() {
        let cut = only(&[
            (1, UP, b"GET /t HTTP/1.1\r\n\r\n"),
            (1, DOWN, b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc"),
        ]);
        assert!(!cut.response.as_ref().unwrap().complete);
        assert_eq!(body(cut.response.as_ref()), "abc");
        let silent = only(&[(1, UP, b"GET /n HTTP/1.1\r\n\r\n")]);
        assert!(
            render(&silent, false)
                .unwrap()
                .contains("(no response captured)")
        );
        let until_close = only(&[
            (1, UP, b"GET /e HTTP/1.1\r\n\r\n"),
            (1, DOWN, b"HTTP/1.1 200 OK\r\n\r\nuntil close"),
        ]);
        assert_eq!(body(until_close.response.as_ref()), "until close");
    }

    fn answered(response_body: &[u8]) -> Exchange {
        let mut wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            response_body.len()
        )
        .into_bytes();
        wire.extend(response_body);
        only(&[
            (1, UP, b"POST /oauth HTTP/1.1\r\nAuthorization: Bearer made-up-value\r\nCookie: sid=made-up\r\nX-Other: kept\r\nContent-Length: 0\r\n\r\n"),
            (1, DOWN, &wire),
        ])
    }

    #[test]
    fn credential_headers_and_credential_named_fields_are_redacted() {
        let exchange = answered(
            br#"{"access_token":"made-up-access","refresh_token":"made-up-refresh","expires_in":3600,"scope":"a b"}"#,
        );
        let text = render(&exchange, false).unwrap();
        for shown in [
            "> authorization: <redacted>",
            "> cookie: <redacted>",
            "> x-other: kept",
            r#""access_token":"<redacted 14 chars>""#,
            r#""expires_in":3600"#,
        ] {
            assert!(text.contains(shown), "{shown} in {text}");
        }
        assert!(!text.contains("made-up"), "{text}");
        assert_eq!(
            redact_json(&json!({"outer": [{"apiKey": "made-up", "name": "kept"}]})),
            json!({"outer": [{"apiKey": "<redacted 7 chars>", "name": "kept"}]})
        );
    }

    #[test]
    fn a_shape_keeps_short_strings_and_a_binary_body_prints_as_its_size() {
        let exchange = answered(
            br#"{"type":"session","id":"a-very-long-identifier-that-exceeds-the-literal-limit","items":[{"n":1},{"n":2}],"flag":true,"none":[],"nothing":null}"#,
        );
        assert!(render(&exchange, true).unwrap().contains(
            r#"{"type":"session","id":"string","items":[{"n":"number"}],"flag":"boolean","none":[],"nothing":null}"#
        ));
        assert!(
            render(&answered(&[0xff, 0xfe, 0xfd]), false)
                .unwrap()
                .contains("(binary, 3 bytes)")
        );
        assert!(exchange.matches("POST /oauth"));
        assert!(!exchange.matches("GET /oauth"));
    }

    const REQUEST: &[u8] = b"GET /api/frame/sync HTTP/1.1\r\nUpgrade: websocket\r\n\r\n";

    fn upgrade(extensions: &str, frames: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Extensions: {extensions}\r\n\r\n"
        )
        .into_bytes();
        out.extend(frames);
        out
    }

    #[test]
    fn an_upgrade_keeps_its_tail_and_prints_each_directions_messages() {
        let client = [
            REQUEST.to_vec(),
            frame(
                0x81,
                br#"{"type":"hello","sync_token":"s3cr3t-value"}"#,
                true,
                false,
            ),
        ]
        .concat();
        let server = upgrade(
            "",
            &[
                text(r#"{"type":"ack","seq":7}"#),
                text("truncated message")[..6].to_vec(),
            ]
            .concat(),
        );
        let exchange = only(&[(1, UP, &client), (1, DOWN, &server)]);
        assert!(exchange.tail.is_some());
        let rendered = render(&exchange, false).unwrap();
        for shown in [
            "=== conn 1 api.example.test (upgraded)",
            r#"ws > text {"type":"hello","sync_token":"<redacted 12 chars>"}"#,
            r#"ws < text {"type":"ack","seq":7}"#,
            "ws < (incomplete: 6 bytes captured, not decoded)",
        ] {
            assert!(rendered.contains(shown), "{shown} in {rendered}");
        }
    }

    #[test]
    fn a_compressed_message_is_printed_and_another_protocols_upgrade_is_left_unread() {
        let body = r#"{"type":"snapshot","files":["a.html","b.css"],"version":3}"#;
        let server = upgrade(
            "permessage-deflate",
            &frame(0xc1, &deflated(&mut compressor(), body), false, false),
        );
        let exchange = only(&[(1, UP, REQUEST), (1, DOWN, &server)]);
        assert!(
            render(&exchange, false)
                .unwrap()
                .contains(&format!("ws < text {body}"))
        );
        assert!(
            render(&exchange, true)
                .unwrap()
                .contains(r#"ws < text {"type":"snapshot","files":["a.html"],"version":"number"}"#)
        );
        let other = only(&[
            (1, UP, b"GET /x HTTP/1.1\r\nUpgrade: h2c\r\n\r\n"),
            (1, DOWN, &upgrade("", &text("ignored"))),
        ]);
        assert!(!render(&other, false).unwrap().contains("ws <"));
    }
}
