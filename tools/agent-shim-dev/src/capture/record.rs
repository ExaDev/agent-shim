//! The record format of the RC rig's SNI proxy capture file, defined once for the proxy that writes it and the decoder that reads it.
//!
//! One record is one socket read, so its size is bounded by the socket's read size and a line never grows without limit. The bytes are kept whole: `utf8` when decoding them as UTF-8 and encoding the result back reproduces them exactly, `base64` otherwise, so a reader recovers the stream byte for byte. `conn` names the connection the chunk belongs to, which is what lets a reader reassemble each connection's two byte streams while several connections interleave in one file; `id` is the order across all of them.

use agent_shim_net::x509::decode_base64url;
use serde_json::{Value, json};

use crate::js;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    ClientToServer,
    ServerToClient,
}

impl Direction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientToServer => "client_to_server",
            Self::ServerToClient => "server_to_client",
        }
    }
}

/// One captured chunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub ts: String,
    pub id: u64,
    pub conn: u64,
    pub dir: Direction,
    pub host: String,
    /// The chunk's bytes, decoded from the record's `enc` and `data`.
    pub bytes: Vec<u8>,
}

impl Record {
    /// The record as its line of the capture file, without the newline.
    pub fn line(&self) -> String {
        let (enc, data) = match std::str::from_utf8(&self.bytes) {
            Ok(text) => ("utf8", text.to_owned()),
            Err(_) => ("base64", js::base64(&self.bytes)),
        };
        js::stringify(&json!({
            "ts": self.ts,
            "id": self.id,
            "conn": self.conn,
            "dir": self.dir.as_str(),
            "host": self.host,
            "enc": enc,
            "data": data,
        }))
    }
}

/// A whole number that JavaScript holds exactly, and is not negative.
fn count(value: Option<&Value>) -> Option<u64> {
    let number = value?.as_f64()?;
    let safe = number >= 0.0 && number.fract() == 0.0 && number <= 9_007_199_254_740_991.0;
    safe.then_some(number as u64)
}

/// The record a parsed line holds, or the names of the fields that are not what the format says.
fn read(value: &Value) -> Result<Record, Vec<&'static str>> {
    let Some(object) = value.as_object() else {
        return Err(vec![""]);
    };
    let text = |name: &str| object.get(name).and_then(Value::as_str);
    let ts = text("ts");
    let id = count(object.get("id"));
    let conn = count(object.get("conn"));
    let dir = match text("dir") {
        Some("client_to_server") => Some(Direction::ClientToServer),
        Some("server_to_client") => Some(Direction::ServerToClient),
        _ => None,
    };
    let host = text("host");
    let enc = text("enc").filter(|enc| matches!(*enc, "utf8" | "base64"));
    let data = text("data");
    let (Some(ts), Some(id), Some(conn), Some(dir), Some(host), Some(enc), Some(data)) =
        (ts, id, conn, dir, host, enc, data)
    else {
        let present = [
            ("ts", ts.is_some()),
            ("id", id.is_some()),
            ("conn", conn.is_some()),
            ("dir", dir.is_some()),
            ("host", host.is_some()),
            ("enc", enc.is_some()),
            ("data", data.is_some()),
        ];
        return Err(present
            .into_iter()
            .filter(|(_, ok)| !ok)
            .map(|(name, _)| name)
            .collect());
    };
    let bytes = if enc == "utf8" {
        data.as_bytes().to_vec()
    } else {
        decode_base64url(data).map_err(|_| vec!["data"])?
    };
    Ok(Record {
        ts: ts.to_owned(),
        id,
        conn,
        dir,
        host: host.to_owned(),
        bytes,
    })
}

/// Parses a capture file's text, one record per line, rejecting any line that is not a current-format record (an older capture lacks `conn` and `enc`) rather than guessing at its bytes.
pub fn parse_capture(text: &str) -> Result<Vec<Record>, String> {
    text.split('\n')
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
        .map(|(index, line)| {
            let value: Value = serde_json::from_str(line)
                .map_err(|error| format!("capture line {} is not JSON: {error}", index + 1))?;
            read(&value).map_err(|fields| {
                format!(
                    "capture line {} is not a lossless-format record (a capture from before the format carried conn and enc cannot be decoded): invalid fields {}",
                    index + 1,
                    fields.join(", ")
                )
            })
        })
        .collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Records numbered in the order the pieces are given, so a test controls how a stream is split and how connections interleave.
    pub fn records(pieces: &[(u64, Direction, &[u8])]) -> Vec<Record> {
        pieces
            .iter()
            .zip(1..)
            .map(|(&(conn, dir, bytes), id)| Record {
                ts: "2026-01-01T00:00:00.000Z".to_owned(),
                id,
                conn,
                dir,
                host: "api.example.test".to_owned(),
                bytes: bytes.to_vec(),
            })
            .collect()
    }

    #[test]
    fn readable_text_stays_text_and_other_bytes_round_trip_through_base64() {
        let large = vec![0xab; 40_000];
        for (bytes, enc) in [
            (b"GET /x HTTP/1.1\r\n\r\n".to_vec(), "utf8"),
            (vec![0x68, 0x69, 0xff, 0xfe, 0x80], "base64"),
            (vec![0, b'A', 0], "utf8"),
            (large, "base64"),
        ] {
            let record = records(&[(1, Direction::ClientToServer, &bytes)]).remove(0);
            let line = record.line();
            assert!(line.contains(&format!("\"enc\":\"{enc}\"")), "{enc}");
            assert_eq!(parse_capture(&line).unwrap(), vec![record]);
        }
    }

    #[test]
    fn a_record_from_before_the_lossless_format_is_refused_by_its_line() {
        let good = records(&[(1, Direction::ClientToServer, b"x")])
            .remove(0)
            .line();
        assert_eq!(parse_capture(&format!("{good}\n\n")).unwrap().len(), 1);
        let older = r#"{"ts":"2026-01-01T00:00:00.000Z","id":1,"dir":"client_to_server","host":"example.test","data":"x"}"#;
        let fault = parse_capture(&format!("{good}\n{older}\n")).unwrap_err();
        assert!(fault.starts_with("capture line 2 "), "{fault}");
        assert!(fault.ends_with("invalid fields conn, enc"), "{fault}");
    }
}
