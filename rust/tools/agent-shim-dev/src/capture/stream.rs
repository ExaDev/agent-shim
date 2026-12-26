//! The websocket frames a front-door capture's recorded streams carried: the door tees the relayed websocket into `logs/frontdoor-capture.jsonl` and never parses it, and this turns the stream-chunk records back into the frame sequence that crossed the wire, per direction, in capture order.
//!
//! Frames are printed one by one, fragments and all, and a capture can legitimately start mid-stream, so an absurd length ends a direction with an error frame instead of failing the run.

use agent_shim_core::numbers::js_number_string;
use agent_shim_net::x509::decode_base64url;
use serde_json::Value;

use crate::js;

/// The largest payload accepted: frames near the protocol's maximum are legal but no real capture holds one, so such a length is treated as garbage rather than buffered for ever.
const MAX_PLAUSIBLE_PAYLOAD: u64 = 67_108_864;

#[derive(Debug, PartialEq, Eq)]
struct Frame {
    fin: bool,
    opcode: &'static str,
    /// The unmasked payload, or why decoding could not proceed, which ends the direction.
    payload: Result<Vec<u8>, String>,
}

/// The incremental decoder of one direction of one stream.
#[derive(Default)]
struct Reader {
    buffer: Vec<u8>,
}

impl Reader {
    fn next(&mut self) -> Option<Frame> {
        let &[first, second] = self.buffer.first_chunk::<2>()?;
        let fin = first & 0x80 != 0;
        let opcode = match first & 0x0f {
            0 => "continuation",
            1 => "text",
            2 => "binary",
            8 => "close",
            9 => "ping",
            10 => "pong",
            _ => "unknown",
        };
        let extended = match second & 0x7f {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let length = if extended == 0 {
            u64::from(second & 0x7f)
        } else {
            self.buffer
                .get(2..2 + extended)?
                .iter()
                .fold(0, |sum, &byte| sum << 8 | u64::from(byte))
        };
        if length > MAX_PLAUSIBLE_PAYLOAD {
            self.buffer.clear();
            return Some(Frame {
                fin,
                opcode,
                // Written as the double it rounds to, which is how a JavaScript reader of the same capture writes a length past 2^53.
                payload: Err(format!(
                    "implausible payload length {}; the capture is not frame-aligned here",
                    js_number_string(length as f64)
                )),
            });
        }
        let start = 2 + extended + if second & 0x80 == 0 { 0 } else { 4 };
        let end = start + usize::try_from(length).ok()?;
        let mut payload = self.buffer.get(start..end)?.to_vec();
        if second & 0x80 != 0 {
            let mask = &self.buffer[start - 4..start];
            for (byte, key) in payload.iter_mut().zip(mask.iter().cycle()) {
                *byte ^= key;
            }
        }
        self.buffer.drain(..end);
        Some(Frame {
            fin,
            opcode,
            payload: Ok(payload),
        })
    }

    /// Buffers one chunk and returns every frame it completes, in order.
    fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        self.buffer.extend_from_slice(chunk);
        std::iter::from_fn(|| self.next()).collect()
    }
}

fn line(ts: &str, arrow: &str, frame: Frame) -> String {
    let Frame {
        fin,
        opcode,
        payload,
    } = frame;
    let more = if fin { "" } else { "+" };
    match payload {
        Err(error) => format!("{ts} {arrow} [{opcode}] DECODE ERROR: {error}"),
        Ok(bytes) if opcode == "text" => {
            let text = String::from_utf8_lossy(&bytes);
            let shown = serde_json::from_str::<Value>(&text)
                .map_or_else(|_| text.into_owned(), |json| js::stringify(&json));
            format!("{ts} {arrow} [{opcode}{more}] {shown}")
        }
        Ok(bytes) => format!(
            "{ts} {arrow} [{opcode}{more}] (binary {}B) {}",
            bytes.len(),
            js::base64(&bytes)
        ),
    }
}

/// The lines printed for a capture's text: every stream's frames, or those of the stream `only` names.
pub fn render(capture: &str, only: Option<f64>) -> Result<Vec<String>, String> {
    let records = capture
        .trim()
        .split('\n')
        .map(|line| {
            serde_json::from_str::<Value>(line).map_err(|error| format!("not JSON: {error}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let text =
        |record: &Value, name: &str| record.get(name).and_then(Value::as_str).map(str::to_owned);
    let id = |record: &Value| record.get("id").and_then(Value::as_f64);
    let kind = |record: &Value, wanted: &str| text(record, "kind").as_deref() == Some(wanted);
    let mut out = Vec::new();
    for stream in records.iter().filter(|record| kind(record, "stream")) {
        let Some(number) = id(stream).filter(|&number| only.is_none_or(|only| number == only))
        else {
            continue;
        };
        let host = text(stream, "host").unwrap_or_else(|| "?".to_owned());
        out.push(format!(
            "\n=== stream {} ({host})",
            js_number_string(number)
        ));
        let mut client = Reader::default();
        let mut server = Reader::default();
        for chunk in records
            .iter()
            .filter(|record| kind(record, "stream-chunk") && id(record) == Some(number))
        {
            let (reader, arrow) = match text(chunk, "dir").as_deref() {
                Some("client-to-server") => (&mut client, "c>s"),
                Some("server-to-client") => (&mut server, "s>c"),
                None => continue,
                Some(other) => return Err(format!("unknown stream direction {other}")),
            };
            let bytes = match text(chunk, "b64") {
                Some(encoded) => decode_base64url(&encoded).map_err(|error| error.to_string())?,
                None => text(chunk, "body").unwrap_or_default().into_bytes(),
            };
            let ts = text(chunk, "ts").unwrap_or_else(|| "?".to_owned());
            out.extend(
                reader
                    .push(&bytes)
                    .into_iter()
                    .map(|frame| line(&ts, arrow, frame)),
            );
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::capture::websocket::tests::{frame, text};

    fn chunk(id: u64, dir: &str, bytes: &[u8]) -> String {
        json!({"ts": "t", "kind": "stream-chunk", "id": id, "dir": dir, "b64": js::base64(bytes)})
            .to_string()
    }

    #[test]
    fn frames_that_straddle_chunks_are_printed_per_direction_with_their_fin_and_errors() {
        let masked = frame(0x81, br#"{"a": 1}"#, true, false);
        let binary = frame(0x02, &[1, 2], false, false);
        let mut absurd = vec![0x81, 127];
        absurd.extend(u64::MAX.to_be_bytes());
        let capture = [
            json!({"kind": "stream", "id": 1, "host": "h.test"}).to_string(),
            chunk(1, "client-to-server", &masked[..3]),
            chunk(1, "server-to-client", &binary),
            chunk(1, "client-to-server", &masked[3..]),
            json!({"kind": "stream-chunk", "id": 1, "dir": "server-to-client", "body": String::from_utf8(text("plain")).unwrap_or_default()}).to_string(),
            chunk(1, "server-to-client", &absurd),
            json!({"kind": "stream", "id": 2}).to_string(),
        ]
        .join("\n");
        let lines = render(&capture, Some(1.0)).unwrap();
        assert_eq!(lines[0], "\n=== stream 1 (h.test)");
        assert_eq!(lines[1], "t s>c [binary+] (binary 2B) AQI=");
        assert_eq!(lines[2], r#"t c>s [text] {"a":1}"#);
        assert!(
            lines
                .last()
                .unwrap()
                .contains("DECODE ERROR: implausible payload length 18446744073709552000;")
        );
        assert_eq!(
            render(&capture, None).unwrap().last().unwrap(),
            "\n=== stream 2 (?)"
        );
    }
}
