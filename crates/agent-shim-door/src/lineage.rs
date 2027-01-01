//! Constant-memory conversation thread SHA-256 lineage hashing.

use agent_shim_core::sha256::Sha256Hasher;

/// Thread hashes identifying the current turn (`own_key`) and one turn earlier (`parent_key`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lineage {
    pub own_key: String,
    pub parent_key: Option<String>,
}

const NESTING_DEPTH_LIMIT: usize = 64;
const MESSAGES_PER_REQUEST_LIMIT: usize = 100_000;
const CONTEXT_WINDOW_TOKENS: usize = 1_000_000;
const BYTES_PER_TOKEN: usize = 4;
const LINEAGE_BODY_BYTES_LIMIT: usize = CONTEXT_WINDOW_TOKENS * BYTES_PER_TOKEN;
const MESSAGES_ARRAY_DEPTH: isize = 2;
const MESSAGES_PER_TURN: usize = 2;

const CACHE_MARKER_KEY: &[u8] = b"\"cache_control\"";
const MESSAGES_KEY: &[u8] = b"\"messages\"";

fn is_thread_member_key(key: &[u8]) -> bool {
    matches!(key, b"\"model\"" | b"\"system\"" | b"\"tools\"")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    String,
    Open,
    Close,
    Colon,
    Comma,
    Scalar,
}

const fn is_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn next_token(body: &[u8], mut index: usize) -> Option<(TokenKind, usize, usize)> {
    while index < body.len() && is_ws(body[index]) {
        index += 1;
    }
    if index >= body.len() {
        return None;
    }
    let start = index;
    let byte = body[index];
    if byte == b'"' {
        let mut end = index + 1;
        while end < body.len() && body[end] != b'"' {
            end += if body[end] == b'\\' { 2 } else { 1 };
        }
        return Some((TokenKind::String, start, (end + 1).min(body.len())));
    }
    let mut end = index + 1;
    match byte {
        b'{' | b'[' => Some((TokenKind::Open, start, end)),
        b'}' | b']' => Some((TokenKind::Close, start, end)),
        b':' => Some((TokenKind::Colon, start, end)),
        b',' => Some((TokenKind::Comma, start, end)),
        _ => {
            while end < body.len() {
                let next = body[end];
                if is_ws(next) || matches!(next, b',' | b'}' | b']' | b':') {
                    break;
                }
                end += 1;
            }
            Some((TokenKind::Scalar, start, end))
        }
    }
}

struct WalkResult {
    abandoned: bool,
    saw_messages: bool,
    elements: usize,
    thread_digest: String,
    messages_digest: String,
    parent_digest: Option<String>,
}

fn walk(body: &[u8], hashing: bool, parent_after: Option<usize>) -> WalkResult {
    let mut thread = Sha256Hasher::new();
    let mut messages = Sha256Hasher::new();
    let mut parent_digest: Option<String> = None;
    let mut elements = 0usize;
    let mut depth: isize = 0;
    let mut top_key: Option<&[u8]> = None;
    let mut in_messages = false;
    let mut saw_messages = false;
    let mut expect_key: Vec<bool> = Vec::with_capacity(16);
    let mut skip_until_depth: Option<isize> = None;
    let mut skip_next_value = false;

    let mut cursor = 0usize;
    let mut lexical_tokens = 0usize;

    while let Some((kind, start, end)) = next_token(body, cursor) {
        lexical_tokens += 1;
        if lexical_tokens > CONTEXT_WINDOW_TOKENS {
            return WalkResult {
                abandoned: true,
                saw_messages,
                elements,
                thread_digest: String::new(),
                messages_digest: String::new(),
                parent_digest: None,
            };
        }
        cursor = end;

        if let Some(target_depth) = skip_until_depth {
            if kind == TokenKind::Open {
                depth += 1;
            } else if kind == TokenKind::Close {
                depth -= 1;
                if depth == target_depth {
                    skip_until_depth = None;
                }
            }
            continue;
        }

        if kind == TokenKind::Comma {
            if let Some(top) = expect_key.last_mut() {
                *top = true;
            }
            continue;
        }

        if kind == TokenKind::Colon {
            if let Some(top) = expect_key.last_mut() {
                *top = false;
            }
            if skip_next_value {
                skip_next_value = false;
                if let Some((val_kind, _, val_end)) = next_token(body, cursor) {
                    cursor = val_end;
                    if val_kind == TokenKind::Open {
                        skip_until_depth = Some(depth);
                        depth += 1;
                    }
                }
            }
            continue;
        }

        let is_key = kind == TokenKind::String && depth >= 1 && expect_key.last() == Some(&true);
        let key_slice = if is_key {
            Some(&body[start..end])
        } else {
            None
        };
        if is_key && key_slice == Some(CACHE_MARKER_KEY) {
            skip_next_value = true;
            continue;
        }
        if depth == 1 && is_key {
            top_key = key_slice;
        }

        let closes_messages =
            kind == TokenKind::Close && in_messages && depth == MESSAGES_ARRAY_DEPTH;
        if hashing
            && !closes_messages
            && !(depth == 1 && is_key && !key_slice.is_some_and(is_thread_member_key))
        {
            if in_messages {
                messages.update(&body[start..end]);
                messages.update(&[0]);
            } else if depth >= 1 && top_key.is_some_and(is_thread_member_key) {
                thread.update(&body[start..end]);
                thread.update(&[0]);
            }
        }

        if kind == TokenKind::Open {
            if usize::try_from(depth).is_ok_and(|d| d >= NESTING_DEPTH_LIMIT) {
                return WalkResult {
                    abandoned: true,
                    saw_messages,
                    elements,
                    thread_digest: String::new(),
                    messages_digest: String::new(),
                    parent_digest: None,
                };
            }
            let starts_messages =
                depth == 1 && top_key == Some(MESSAGES_KEY) && body[start] == b'[' && !saw_messages;
            depth += 1;
            expect_key.push(body[start] == b'{');
            if starts_messages {
                in_messages = true;
                saw_messages = true;
            }
        } else if kind == TokenKind::Close {
            expect_key.pop();
            depth -= 1;
            if in_messages && depth == 1 {
                in_messages = false;
            } else if in_messages && depth == 2 {
                elements += 1;
                if hashing && parent_after == Some(elements) {
                    parent_digest = Some(messages.clone().finalize_hex());
                }
                if elements > MESSAGES_PER_REQUEST_LIMIT {
                    return WalkResult {
                        abandoned: true,
                        saw_messages,
                        elements,
                        thread_digest: String::new(),
                        messages_digest: String::new(),
                        parent_digest: None,
                    };
                }
            }
        } else if in_messages && depth == 2 && kind == TokenKind::Scalar {
            elements += 1;
            if hashing && parent_after == Some(elements) {
                parent_digest = Some(messages.clone().finalize_hex());
            }
            if elements > MESSAGES_PER_REQUEST_LIMIT {
                return WalkResult {
                    abandoned: true,
                    saw_messages,
                    elements,
                    thread_digest: String::new(),
                    messages_digest: String::new(),
                    parent_digest: None,
                };
            }
        }
        if depth < 0 {
            break;
        }
    }

    WalkResult {
        abandoned: false,
        saw_messages,
        elements,
        thread_digest: thread.finalize_hex(),
        messages_digest: messages.finalize_hex(),
        parent_digest,
    }
}

/// Computes the conversation lineage (`own_key` and two-messages-earlier `parent_key`) for a
/// Messages request body without deserializing into DOM objects (`lineageOf`).
#[must_use]
pub fn lineage_of(body: &[u8]) -> Option<Lineage> {
    if body.len() > LINEAGE_BODY_BYTES_LIMIT {
        return None;
    }
    let counted = walk(body, false, None);
    if counted.abandoned || !counted.saw_messages {
        return None;
    }
    let parent_after =
        (counted.elements > MESSAGES_PER_TURN).then(|| counted.elements - MESSAGES_PER_TURN);
    let hashed = walk(body, true, parent_after);
    let combine = |msg_hex: &str| {
        let mut h = Sha256Hasher::new();
        h.update(hashed.thread_digest.as_bytes());
        h.update(msg_hex.as_bytes());
        h.finalize_hex()
    };
    Some(Lineage {
        own_key: combine(&hashed.messages_digest),
        parent_key: hashed.parent_digest.as_deref().map(combine),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_key_matches_previous_turn_and_ignores_cache_control_and_metadata() {
        let turn1 = br#"{"model":"claude-sonnet-4-6","system":"sys","max_tokens":100,"messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}"#;
        let turn2 = br#"{"model":"claude-sonnet-4-6","system":"sys","max_tokens":200,"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]},{"role":"assistant","content":"hello"},{"role":"user","content":"next"}]}"#;

        let l1 = lineage_of(turn1).unwrap();
        let l2 = lineage_of(turn2).unwrap();
        assert_eq!(l1.parent_key, None);
        assert_eq!(l2.parent_key.as_deref(), Some(l1.own_key.as_str()));
        assert_ne!(l2.own_key, l1.own_key);

        assert!(lineage_of(br#"{"model":"x"}"#).is_none());
    }

    #[test]
    fn a_body_no_conversation_could_be_has_no_lineage() {
        let body = |messages: &str| format!(r#"{{"model":"m","messages":[{messages}]}}"#);
        let said = |content: &str| body(&format!(r#"{{"role":"user","content":{content}}}"#));
        let repeated = |item: &str, count: usize| vec![item; count].join(",");

        let many = lineage_of(body(&repeated("{}", 90_000)).as_bytes()).unwrap();
        assert!(many.parent_key.is_some_and(|parent| parent != many.own_key));
        for (what, body) in [
            (
                "nesting",
                said(&format!("{}{}", "[".repeat(100_000), "]".repeat(100_000))),
            ),
            (
                "messages",
                body(&repeated("{}", MESSAGES_PER_REQUEST_LIMIT + 1)),
            ),
            (
                "bytes",
                said(&format!("\"{}\"", "a".repeat(LINEAGE_BODY_BYTES_LIMIT))),
            ),
            (
                "tokens",
                said(&format!("[{}]", repeated("1", CONTEXT_WINDOW_TOKENS + 1))),
            ),
        ] {
            assert!(lineage_of(body.as_bytes()).is_none(), "too much {what}");
        }
    }
}
