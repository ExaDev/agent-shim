//! The model and advisor of the newest assistant record the API served in a session's transcript.

use serde_json::Value;

use crate::ports::Ports;
use crate::record::text;
use crate::sanitise::{bounded_display_text, is_js_space};

/// How many bytes one read takes in while looking back through a transcript: large enough that the newest assistant record, a few kilobytes, nearly always lies inside the first read, and small enough that finding it costs little. A record larger than this is found by reading further back, a chunk at a time.
pub const TRANSCRIPT_CHUNK_BYTES: u64 = 65_536;
/// The most bytes of a transcript one render reads while looking for the newest assistant record: the per-refresh read budget the statusline holds itself to. Beyond it the model and advisor read as unknown.
pub const MAX_TRANSCRIPT_SCAN_BYTES: u64 = 4_194_304;
/// The model name Claude Code writes on an assistant record it generated itself (an API error, an interrupt) rather than one the API served.
const SYNTHETIC_MODEL: &str = "<synthetic>";
const NEWLINE: u8 = 0x0a;

/// What the model and advisor segments take from the newest assistant record of a transcript.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptIdentity {
    /// The model the record says served it, which differs from the client's own name for it behind a proxy.
    pub model: Option<String>,
    /// The advisor model the record carries once `/advisor` has been set.
    pub advisor: Option<String>,
}

/// Whether `line` says it is an assistant record: `"type"`, a colon and `"assistant"`, with white space allowed between them. Only such a line is worth parsing: a user line can carry megabytes of tool output or an image.
fn says_assistant(line: &str) -> bool {
    let mut from = 0;
    while let Some(found) = line[from..].find("\"type\"") {
        let after = &line[from + found + "\"type\"".len()..];
        let after = after.trim_start_matches(is_js_space);
        if let Some(rest) = after.strip_prefix(':')
            && rest
                .trim_start_matches(is_js_space)
                .starts_with("\"assistant\"")
        {
            return true;
        }
        from += found + 1;
    }
    false
}

/// The identity a transcript line states, or `None` when it is not an assistant record the API served. A line that is not a record is skipped: a transcript being appended to can end mid-record at the moment it is read, and the records before it are still good.
fn identity_of_line(line: &str) -> Option<TranscriptIdentity> {
    if !says_assistant(line) {
        return None;
    }
    let record: Value = serde_json::from_str(line).ok()?;
    if !record.is_object() || text(&record, "type") != Some("assistant") {
        return None;
    }
    let model = bounded_display_text(
        record
            .get("message")
            .filter(|message| message.is_object())
            .and_then(|message| text(message, "model"))
            .unwrap_or(""),
    );
    if model.is_empty() || model == SYNTHETIC_MODEL {
        return None;
    }
    let advisor = bounded_display_text(text(&record, "advisorModel").unwrap_or(""));
    Some(TranscriptIdentity {
        model: Some(model),
        advisor: if advisor.is_empty() {
            None
        } else {
            Some(advisor)
        },
    })
}

/// `bytes` cut at its newlines: the part before the first (which continues a line that began in an earlier chunk) and the segments after it, oldest first, the last of which continues into the next chunk. The segments are empty when `bytes` holds no newline.
fn split_at_newlines(bytes: &[u8]) -> (&[u8], Vec<&[u8]>) {
    let Some(first_break) = bytes.iter().position(|byte| *byte == NEWLINE) else {
        return (bytes, Vec::new());
    };
    (
        &bytes[..first_break],
        bytes[first_break + 1..]
            .split(|byte| *byte == NEWLINE)
            .collect(),
    )
}

/// The model and advisor of the newest assistant record the API served in the session's transcript, or neither when there is none within `MAX_TRANSCRIPT_SCAN_BYTES` of its end. The transcript is read backwards a chunk at a time and the lines are examined newest first, so the cost is the distance back to the record.
pub fn read_transcript_identity(ports: &dyn Ports, transcript_path: &str) -> TranscriptIdentity {
    let Some(size) = ports
        .read_range(transcript_path, 0, 0)
        .map(|range| range.size)
    else {
        return TranscriptIdentity::default();
    };
    // The part of the line that the bytes read so far begin inside, in pieces: the line is whole once a newline, or the start of the file, lies before it.
    let mut carry: Vec<Vec<u8>> = Vec::new();
    let floor = size.saturating_sub(MAX_TRANSCRIPT_SCAN_BYTES);
    let mut end = size;
    while end > floor {
        let start = floor.max(end.saturating_sub(TRANSCRIPT_CHUNK_BYTES));
        let Some(chunk) = ports.read_range(transcript_path, start, end - start) else {
            return TranscriptIdentity::default();
        };
        let (head, rest) = split_at_newlines(&chunk.bytes);
        if rest.is_empty() {
            carry.insert(0, head.to_vec());
            end = floor.max(end.saturating_sub(TRANSCRIPT_CHUNK_BYTES));
            continue;
        }
        // The last segment continues the line the later chunks began inside, so it is whole once they are joined to it; the segments before it are whole lines already.
        let mut newest_first = rest.into_iter().rev();
        if let Some(tail) = newest_first.next() {
            let mut whole = tail.to_vec();
            for piece in &carry {
                whole.extend_from_slice(piece);
            }
            let lines = std::iter::once(whole).chain(newest_first.map(<[u8]>::to_vec));
            for line in lines {
                if let Some(found) = identity_of_line(&String::from_utf8_lossy(&line)) {
                    return found;
                }
            }
        }
        carry = vec![head.to_vec()];
        end = floor.max(end.saturating_sub(TRANSCRIPT_CHUNK_BYTES));
    }
    // Reaching the start of the file makes the carried line whole: it is the file's first line.
    if floor == 0 {
        return identity_of_line(&String::from_utf8_lossy(&carry.concat())).unwrap_or_default();
    }
    TranscriptIdentity::default()
}
