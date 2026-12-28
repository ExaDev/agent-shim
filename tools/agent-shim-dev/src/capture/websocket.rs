//! The bytes one direction of an upgraded connection carried after the `101` response, read back into the messages they framed (RFC 6455), with client masking removed, fragments joined and `permessage-deflate` (RFC 7692) undone.
//!
//! Each direction is decoded on its own, because the capture's two byte streams carry no ordering between them: the messages of one direction keep their order, and nothing says how a client message interleaved with a server one.

use miniz_oxide::DataFormat;
use miniz_oxide::inflate::stream::InflateState;

use super::content::inflate_into;
use super::record::Direction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Binary,
    Ping,
    Pong,
    Close,
}

impl Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Binary => "binary",
            Self::Ping => "ping",
            Self::Pong => "pong",
            Self::Close => "close",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub kind: Kind,
    /// The message payload after unmasking and, for a compressed data message, decompression.
    pub payload: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct Stream {
    pub messages: Vec<Message>,
    /// Bytes of a frame or fragmented message the capture ends in the middle of, which are not decoded.
    pub trailing_bytes: usize,
}

/// What the handshake negotiated, from the `Sec-WebSocket-Extensions` header of the `101` response.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Negotiation {
    pub deflate: bool,
    /// Whether the client starts every message with an empty compression window.
    pub client_no_context_takeover: bool,
    /// The same for the server.
    pub server_no_context_takeover: bool,
}

/// Reads the negotiated extensions: `permessage-deflate` and its two context-takeover parameters, which name the sender, so `client_no_context_takeover` governs the client's messages. Any other extension is an error, because it would change the bytes this decoder reads.
pub fn negotiation_of(header: Option<&str>) -> Result<Negotiation, String> {
    let mut negotiation = Negotiation::default();
    for extension in header.unwrap_or_default().split(',') {
        let parts: Vec<String> = extension
            .split(';')
            .map(|part| part.trim().to_lowercase())
            .collect();
        let Some((name, parameters)) = parts.split_first() else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if name != "permessage-deflate" {
            return Err(format!("unsupported websocket extension: {name}"));
        }
        let has = |wanted: &str| parameters.iter().any(|parameter| parameter == wanted);
        negotiation = Negotiation {
            deflate: true,
            client_no_context_takeover: has("client_no_context_takeover"),
            server_no_context_takeover: has("server_no_context_takeover"),
        };
    }
    Ok(negotiation)
}

const CONTINUATION: u8 = 0x0;
const FIN: u8 = 0x80;
const RSV1: u8 = 0x40;
const RESERVED: u8 = 0x30;
/// The tail every deflate message loses on the wire: an empty stored block, appended again before inflating (RFC 7692 section 7.2.2).
const DEFLATE_TAIL: [u8; 4] = [0, 0, 0xff, 0xff];

struct Frame {
    fin: bool,
    compressed: bool,
    opcode: u8,
    payload: Vec<u8>,
    end: usize,
}

/// The frame at `offset`, or `None` when the stream ends before the frame does.
fn read_frame(stream: &[u8], offset: usize) -> Result<Option<Frame>, String> {
    let Some(&[first, second]) = stream.get(offset..offset + 2) else {
        return Ok(None);
    };
    if first & RESERVED != 0 {
        return Err(format!(
            "websocket frame at byte {offset} sets RSV2 or RSV3, which no negotiated extension uses"
        ));
    }
    let mut at = offset + 2;
    let mut take = |count: usize| {
        let bytes = stream.get(at..at.checked_add(count)?)?;
        at += count;
        Some(bytes)
    };
    let length = match second & 0x7f {
        126 => take(2).map(|bytes| bytes.iter().fold(0, |sum, &b| sum << 8 | u64::from(b))),
        127 => take(8).map(|bytes| bytes.iter().fold(0, |sum, &b| sum << 8 | u64::from(b))),
        short => Some(u64::from(short)),
    };
    let Some(length) = length else {
        return Ok(None);
    };
    if length > 9_007_199_254_740_991 {
        return Err(format!(
            "websocket frame at byte {offset} declares a payload of {length} bytes"
        ));
    }
    let mask = if second & 0x80 == 0 {
        None
    } else {
        match take(4) {
            Some(mask) => Some(mask),
            None => return Ok(None),
        }
    };
    let Some(payload) = usize::try_from(length).ok().and_then(&mut take) else {
        return Ok(None);
    };
    let mut payload = payload.to_vec();
    if let Some(mask) = mask {
        for (byte, key) in payload.iter_mut().zip(mask.iter().cycle()) {
            *byte ^= key;
        }
    }
    Ok(Some(Frame {
        fin: first & FIN != 0,
        compressed: first & RSV1 != 0,
        opcode: first & 0x0f,
        payload,
        end: at,
    }))
}

/// A message being put together from its frames.
struct Open {
    kind: Kind,
    compressed: bool,
    parts: Vec<u8>,
    start: usize,
}

/// Decodes the messages one direction of an upgraded connection carried.
pub fn decode_frames(
    stream: &[u8],
    direction: Direction,
    negotiation: Negotiation,
) -> Result<Stream, String> {
    let no_context_takeover = match direction {
        Direction::ClientToServer => negotiation.client_no_context_takeover,
        Direction::ServerToClient => negotiation.server_no_context_takeover,
    };
    let mut messages = Vec::new();
    let mut offset = 0;
    let mut open: Option<Open> = None;
    // The inflater keeps the window of what it has written, which is the context a sender that keeps its own refers back to.
    let mut inflater = InflateState::new_boxed(DataFormat::Raw);
    let mut finish = |message: Open| -> Result<Message, String> {
        let Open {
            kind,
            compressed,
            mut parts,
            ..
        } = message;
        if compressed {
            if !negotiation.deflate {
                return Err(
                    "websocket message sets RSV1 but permessage-deflate was not negotiated"
                        .to_owned(),
                );
            }
            parts.extend(DEFLATE_TAIL);
            let mut payload = Vec::new();
            let (_, ended) = inflate_into(&mut inflater, &parts, &mut payload)?;
            // A sender that closed its stream starts the next message in a new one.
            if ended || no_context_takeover {
                inflater = InflateState::new_boxed(DataFormat::Raw);
            }
            parts = payload;
        }
        Ok(Message {
            kind,
            payload: parts,
        })
    };
    while let Some(frame) = read_frame(stream, offset)? {
        let control = match frame.opcode {
            0x8 => Some(Kind::Close),
            0x9 => Some(Kind::Ping),
            0xa => Some(Kind::Pong),
            _ => None,
        };
        if let Some(kind) = control {
            messages.push(Message {
                kind,
                payload: frame.payload,
            });
        } else if frame.opcode == CONTINUATION {
            let Some(mut message) = open.take() else {
                return Err(format!(
                    "websocket continuation frame at byte {offset} has no message to continue"
                ));
            };
            message.parts.extend(frame.payload);
            if frame.fin {
                messages.push(finish(message)?);
            } else {
                open = Some(message);
            }
        } else {
            let kind = match frame.opcode {
                0x1 => Kind::Text,
                0x2 => Kind::Binary,
                other => {
                    return Err(format!(
                        "websocket frame at byte {offset} has reserved opcode {other}"
                    ));
                }
            };
            if open.is_some() {
                return Err(format!(
                    "websocket data frame at byte {offset} starts a message inside an unfinished one"
                ));
            }
            let message = Open {
                kind,
                compressed: frame.compressed,
                parts: frame.payload,
                start: offset,
            };
            if frame.fin {
                messages.push(finish(message)?);
            } else {
                open = Some(message);
            }
        }
        offset = frame.end;
    }
    let start = open.map_or(offset, |message| message.start);
    Ok(Stream {
        messages,
        trailing_bytes: stream.len() - start,
    })
}

#[cfg(test)]
pub mod tests {
    use miniz_oxide::deflate::core::{CompressorOxide, create_comp_flags_from_zip_params};
    use miniz_oxide::deflate::stream::deflate;
    use miniz_oxide::{MZFlush, MZStatus};

    use super::*;

    const OPCODE_TEXT: u8 = 1;
    const MASK_KEY: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

    /// One frame as an endpoint would write it: `first` is the whole first byte, and the length takes the shortest form unless `wide` forces the 64-bit one.
    pub fn frame(first: u8, payload: &[u8], masked: bool, wide: bool) -> Vec<u8> {
        let mask_bit = if masked { 0x80 } else { 0 };
        let mut out = vec![first];
        if wide || payload.len() > 0xffff {
            out.push(mask_bit | 127);
            out.extend((payload.len() as u64).to_be_bytes());
        } else if payload.len() >= 126 {
            out.push(mask_bit | 126);
            out.extend((payload.len() as u16).to_be_bytes());
        } else {
            out.push(mask_bit | payload.len() as u8);
        }
        if masked {
            out.extend(MASK_KEY);
            out.extend(
                payload
                    .iter()
                    .zip(MASK_KEY.iter().cycle())
                    .map(|(b, k)| b ^ k),
            );
        } else {
            out.extend(payload);
        }
        out
    }

    pub fn text(value: &str) -> Vec<u8> {
        frame(FIN | OPCODE_TEXT, value.as_bytes(), false, false)
    }

    /// What a permessage-deflate sender puts on the wire for one message: the raw deflate stream with its trailing empty block removed, continuing from what `compressor` has already sent.
    pub fn deflated(compressor: &mut CompressorOxide, value: &str) -> Vec<u8> {
        let mut out = vec![0; value.len() + 1024];
        let result = deflate(compressor, value.as_bytes(), &mut out, MZFlush::Sync);
        assert_eq!(result.status, Ok(MZStatus::Ok));
        assert_eq!(result.bytes_consumed, value.len());
        out.truncate(result.bytes_written - DEFLATE_TAIL.len());
        out
    }

    pub fn compressor() -> Box<CompressorOxide> {
        Box::new(CompressorOxide::new(create_comp_flags_from_zip_params(
            6, -15, 0,
        )))
    }

    fn decode(
        stream: &[u8],
        negotiation: Negotiation,
    ) -> Result<(Vec<(Kind, String)>, usize), String> {
        let decoded = decode_frames(stream, Direction::ServerToClient, negotiation)?;
        Ok((
            decoded
                .messages
                .into_iter()
                .map(|m| (m.kind, String::from_utf8_lossy(&m.payload).into_owned()))
                .collect(),
            decoded.trailing_bytes,
        ))
    }

    fn texts(values: &[&str]) -> Vec<(Kind, String)> {
        values
            .iter()
            .map(|v| (Kind::Text, (*v).to_owned()))
            .collect()
    }

    #[test]
    fn unmasked_masked_and_long_frames_are_read_in_order() {
        let medium = "m".repeat(126);
        let large = "l".repeat(0x1_0000);
        let stream = [
            text(&medium),
            text(&large),
            frame(FIN | OPCODE_TEXT, b"w", false, true),
            frame(FIN | OPCODE_TEXT, b"hello", true, false),
        ]
        .concat();
        assert_eq!(
            decode(&stream, Negotiation::default()).unwrap(),
            (texts(&[&medium, &large, "w", "hello"]), 0)
        );
    }

    #[test]
    fn fragments_are_joined_with_a_ping_allowed_between_them() {
        let stream = [
            frame(OPCODE_TEXT, b"frag", false, false),
            frame(FIN | 0x9, b"p", false, false),
            frame(CONTINUATION, b"ment", false, false),
            frame(FIN | CONTINUATION, b"ed", false, false),
        ]
        .concat();
        assert_eq!(
            decode(&stream, Negotiation::default()).unwrap().0,
            vec![
                (Kind::Ping, "p".to_owned()),
                (Kind::Text, "fragmented".to_owned())
            ]
        );
    }

    #[test]
    fn a_message_the_capture_ends_in_is_counted_from_its_first_frame() {
        let cut = text("cut off here");
        let stream = [text("complete"), cut[..6].to_vec()].concat();
        assert_eq!(
            decode(&stream, Negotiation::default()).unwrap(),
            (texts(&["complete"]), 6)
        );
        let first = frame(OPCODE_TEXT, b"start", false, false);
        let stream = [text("done"), first.clone()].concat();
        assert_eq!(
            decode(&stream, Negotiation::default()).unwrap(),
            (texts(&["done"]), first.len())
        );
    }

    #[test]
    fn a_stray_continuation_and_reserved_bits_are_refused() {
        let stray = frame(FIN | CONTINUATION, b"x", false, false);
        assert!(
            decode(&stray, Negotiation::default())
                .unwrap_err()
                .contains("no message to continue")
        );
        let reserved = frame(FIN | 0x20 | OPCODE_TEXT, b"x", false, false);
        assert!(
            decode(&reserved, Negotiation::default())
                .unwrap_err()
                .contains("RSV2 or RSV3")
        );
    }

    #[test]
    fn a_kept_context_carries_the_window_and_a_fragmented_message_takes_the_first_frames_flag() {
        let repeated = "the same words again and again, ".repeat(20);
        let second = format!("{repeated}and then some more");
        let mut sender = compressor();
        let one = deflated(&mut sender, &repeated);
        let two = deflated(&mut sender, &second);
        let half = two.len() / 2;
        let stream = [
            frame(FIN | RSV1 | OPCODE_TEXT, &one, false, false),
            frame(RSV1 | OPCODE_TEXT, &two[..half], false, false),
            frame(FIN | CONTINUATION, &two[half..], false, false),
        ]
        .concat();
        let takeover = negotiation_of(Some("permessage-deflate")).unwrap();
        assert_eq!(
            decode(&stream, takeover).unwrap().0,
            texts(&[&repeated, &second])
        );
    }

    #[test]
    fn no_context_takeover_starts_every_message_fresh_and_names_its_sender() {
        let negotiation =
            negotiation_of(Some("permessage-deflate; server_no_context_takeover")).unwrap();
        assert!(!negotiation.client_no_context_takeover && negotiation.server_no_context_takeover);
        let repeated = "the same words again and again, ".repeat(20);
        let one = frame(
            FIN | RSV1 | OPCODE_TEXT,
            &deflated(&mut compressor(), &repeated),
            false,
            false,
        );
        let stream = [one.clone(), one].concat();
        assert_eq!(
            decode(&stream, negotiation).unwrap().0,
            texts(&[&repeated, &repeated])
        );
    }

    #[test]
    fn compression_that_was_not_negotiated_and_other_extensions_are_refused() {
        let stream = frame(
            FIN | RSV1 | OPCODE_TEXT,
            &deflated(&mut compressor(), "x"),
            false,
            false,
        );
        assert!(
            decode(&stream, Negotiation::default())
                .unwrap_err()
                .contains("not negotiated")
        );
        assert!(negotiation_of(Some("x-webkit-deflate-frame")).is_err());
        assert_eq!(negotiation_of(None).unwrap(), Negotiation::default());
    }
}
