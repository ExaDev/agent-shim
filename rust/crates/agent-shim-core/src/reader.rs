//! What the session's transcript says, read through the ports and kept between refreshes.

use serde_json::{Value, json};

use crate::activity::{
    ActivityFacts, ActivityLatest, ActivityState, activity_facts_of, bash_live_limit_ms,
    fold_activity, fold_activity_latest, replay_memory_of,
};
use crate::cache_file::{cache_file_for, load_cache, save_cache};
use crate::json_read::{boolean, count, flag, required, strict, text};
use crate::ports::Ports;
use crate::session::{
    LatestState, SessionState, SessionTiming, fold_latest, fold_session, session_timing,
};
use crate::sha256::{hex, sha256};
use crate::tokens::{Counts, TokenState, fold_tokens};

/// The most bytes one read of a transcript takes in. A transcript grows to many megabytes and the statusline reads it at every refresh, so the work is bounded by bytes: a refresh reads at most this much from where the last one stopped, and a transcript that has grown by more than this since (or that has never been read) is caught up over several refreshes.
pub const MAX_TRANSCRIPT_READ_BYTES: u64 = 4_194_304;
/// The most of a transcript's first line that identifies it: a cache describes one file, and the file at a path can be replaced by another that is longer than the old one, so the cache keeps a digest of the first line, cut at this many bytes for a line longer than that.
pub const FINGERPRINT_BYTES: u64 = 4_096;
const NEWLINE: u8 = 0x0a;
/// The kind of cache file this reader keeps, apart from the TypeScript reader's so the two never read each other's state as absent and start over, and the version of what it holds: a file of another version is read as absent.
const CACHE_KIND: &str = "transcript-native";
const CACHE_VERSION: f64 = 9.0;

/// The latest-state facts folded from the end of a transcript, and where that fold has read to.
#[derive(Clone, Debug, PartialEq)]
struct Newer {
    offset: u64,
    state: LatestState,
    activity: ActivityLatest,
}

/// What the cache holds.
#[derive(Clone, Debug, PartialEq)]
struct TranscriptCache {
    /// A digest of the transcript's first line when this was written: another file at the same path has another one.
    fingerprint: String,
    /// How far into the transcript the state has been folded: the start of a line, except while `skipping`.
    offset: u64,
    /// False once a line was skipped without being folded, so the state is missing what it said for good.
    complete: bool,
    /// True while the offset lies inside a line that was too big to read, which is passed a window at a time until its end.
    skipping: bool,
    session: SessionState,
    tokens: TokenState,
    activity: ActivityState,
    /// While the cumulative facts are being caught up, the latest-state facts folded from the end of the transcript.
    newer: Option<Newer>,
}

impl TranscriptCache {
    fn empty() -> Self {
        Self {
            fingerprint: String::new(),
            offset: 0,
            complete: true,
            skipping: false,
            session: SessionState::default(),
            tokens: TokenState::default(),
            activity: ActivityState::default(),
            newer: None,
        }
    }

    fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("version".to_owned(), json!(CACHE_VERSION));
        map.insert("fingerprint".to_owned(), json!(self.fingerprint));
        map.insert("offset".to_owned(), json!(self.offset));
        map.insert("complete".to_owned(), json!(self.complete));
        if self.skipping {
            map.insert("skipping".to_owned(), json!(true));
        }
        map.insert("session".to_owned(), self.session.to_json());
        map.insert("tokens".to_owned(), self.tokens.to_json());
        map.insert("activity".to_owned(), self.activity.to_json());
        if let Some(newer) = &self.newer {
            map.insert("newer".to_owned(), json!({ "offset": newer.offset, "state": newer.state.to_json(), "activity": newer.activity.to_json() }));
        }
        Value::Object(map)
    }

    fn from_json(value: &Value) -> Option<Self> {
        let map = strict(
            value,
            &[
                "version",
                "fingerprint",
                "offset",
                "complete",
                "skipping",
                "session",
                "tokens",
                "activity",
                "newer",
            ],
        )?;
        if required(map, "version", crate::json_read::number)? != CACHE_VERSION {
            return None;
        }
        let newer = match map.get("newer") {
            None => None,
            Some(newer) => {
                let newer = strict(newer, &["offset", "state", "activity"])?;
                Some(Newer {
                    offset: required(newer, "offset", count)? as u64,
                    state: LatestState::from_json(newer.get("state")?)?,
                    activity: ActivityLatest::from_json(newer.get("activity")?)?,
                })
            }
        };
        Some(Self {
            fingerprint: required(map, "fingerprint", text)?,
            offset: required(map, "offset", count)? as u64,
            complete: required(map, "complete", boolean)?,
            skipping: flag(map, "skipping")?,
            session: SessionState::from_json(map.get("session")?)?,
            tokens: TokenState::from_json(map.get("tokens")?)?,
            activity: ActivityState::from_json(map.get("activity")?)?,
            newer,
        })
    }
}

/// What the transcript says, as the statusline's elements read it.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptFacts {
    /// The transcript's size in bytes when it was read.
    pub bytes: u64,
    /// False while the reader is still catching up with a transcript bigger than a read takes in, or for good once it skipped a line bigger than a read, so a count over the whole session (compactions, tokens) may fall short of the truth.
    pub complete: bool,
    pub session: SessionTiming,
    /// The tokens the session has used, over every response read.
    pub tokens: Counts,
    /// What the session is doing.
    pub activity: ActivityFacts,
}

/// The records of the whole lines of `bytes`, in order, passed to `visit`, and how many bytes those lines took: only whole lines are taken, so a record the client is still writing is read at the next refresh.
fn each_record(bytes: &[u8], mut visit: impl FnMut(&Value)) -> usize {
    let end = bytes
        .iter()
        .rposition(|byte| *byte == NEWLINE)
        .map_or(0, |at| at + 1);
    for line in String::from_utf8_lossy(&bytes[..end]).split('\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<Value>(line)
            && record.is_object()
        {
            visit(&record);
        }
    }
    end
}

/// A digest of the transcript's first line, or of its first `FINGERPRINT_BYTES` when that line is longer.
fn fingerprint_of(head: &[u8]) -> String {
    let limited = &head[..head.len().min(FINGERPRINT_BYTES as usize)];
    let end = limited
        .iter()
        .position(|byte| *byte == NEWLINE)
        .map_or(limited.len(), |at| at + 1);
    hex(&sha256(&limited[..end]))
}

fn facts_of(
    size: u64,
    cache: &TranscriptCache,
    reached_end: bool,
    now_ms: f64,
    env: &std::collections::BTreeMap<String, String>,
) -> TranscriptFacts {
    TranscriptFacts {
        bytes: size,
        complete: cache.complete && reached_end,
        session: session_timing(
            &cache.session,
            cache.newer.as_ref().map(|newer| &newer.state),
        ),
        tokens: cache.tokens.totals,
        activity: activity_facts_of(
            &cache.activity,
            now_ms,
            bash_live_limit_ms(env),
            cache.newer.as_ref().map(|newer| &newer.activity),
        ),
    }
}

/// `cache` moved on over `window`, the bytes that follow its offset. When the offset is inside a line that was skipped, the rest of that line is passed first. The whole lines of what is left are folded; a window that holds none is either a line still being written (when it reached the end of the transcript) or a line bigger than a read, which is skipped.
fn advance(cache: &TranscriptCache, window: &[u8], reached_end: bool) -> TranscriptCache {
    let mut offset = cache.offset;
    let mut bytes = window;
    if cache.skipping {
        let Some(line_end) = bytes.iter().position(|byte| *byte == NEWLINE) else {
            // Still inside the line: nothing in this window is a line start.
            return TranscriptCache {
                offset: offset + bytes.len() as u64,
                ..cache.clone()
            };
        };
        offset += line_end as u64 + 1;
        bytes = &bytes[line_end + 1..];
    }
    let (mut session, mut tokens, mut activity) = (
        cache.session.clone(),
        cache.tokens.clone(),
        cache.activity.clone(),
    );
    let consumed = each_record(bytes, |record| {
        session = fold_session(&session, record);
        tokens = fold_tokens(&tokens, record);
        activity = fold_activity(&activity, record);
    });
    if consumed == 0 && !bytes.is_empty() && !reached_end {
        let mut skipped = cache.session.clone();
        if skipped.started_at_ms.is_none() {
            skipped.start_unknown = true;
        }
        return TranscriptCache {
            offset: offset + bytes.len() as u64,
            complete: false,
            skipping: true,
            session: skipped,
            ..cache.clone()
        };
    }
    TranscriptCache {
        fingerprint: cache.fingerprint.clone(),
        offset: offset + consumed as u64,
        complete: cache.complete,
        skipping: false,
        session,
        tokens,
        activity,
        newer: None,
    }
}

/// What the session's transcript says, read through the ports and kept between refreshes. A refresh reads one window of the transcript, `MAX_TRANSCRIPT_READ_BYTES`, from where the cache ends (the start of the file when there is none) and folds its whole lines in order, so a transcript bigger than a window is caught up over successive refreshes. `None` when the transcript cannot be read.
pub fn read_transcript(
    ports: &dyn Ports,
    env: &std::collections::BTreeMap<String, String>,
    transcript_path: &str,
    now_ms: f64,
) -> Option<TranscriptFacts> {
    let file = cache_file_for(ports, CACHE_KIND, transcript_path);
    let loaded = load_cache(ports, &file, TranscriptCache::from_json);
    let head = loaded
        .as_ref()
        .and_then(|_| ports.read_range(transcript_path, 0, FINGERPRINT_BYTES));
    // A cache is for the file it was written from: a shorter file, or one that begins differently, has taken the path's place.
    let cached = match (&loaded, &head) {
        (Some(loaded), Some(head))
            if head.size >= loaded.offset && fingerprint_of(&head.bytes) == loaded.fingerprint =>
        {
            Some(loaded.clone())
        }
        _ => None,
    };
    let from = cached.as_ref().map_or(0, |cached| cached.offset);
    let window = ports.read_range(transcript_path, from, MAX_TRANSCRIPT_READ_BYTES)?;
    let base = cached.clone().unwrap_or_else(TranscriptCache::empty);
    let previous_newer = base.newer.clone();
    let reached_end = window.size - from <= MAX_TRANSCRIPT_READ_BYTES;
    let mut advanced = advance(
        &TranscriptCache {
            newer: None,
            ..base.clone()
        },
        &window.bytes,
        reached_end,
    );
    // While the cumulative facts are behind, the latest-state ones are folded from the end of the transcript, so what the session last did is not hidden for as many refreshes as the catching up takes.
    advanced.newer = if reached_end {
        None
    } else {
        newer_from(
            ports,
            transcript_path,
            window.size,
            previous_newer.as_ref(),
            &advanced,
        )
    };
    if advanced.offset > base.offset {
        // A cache is written only once a line is complete, so the digest of a first line still being written is never kept.
        let fingerprint = if cached.is_none() {
            fingerprint_of(&window.bytes)
        } else {
            base.fingerprint.clone()
        };
        save_cache(
            ports,
            &file,
            &TranscriptCache {
                fingerprint,
                ..advanced.clone()
            }
            .to_json(),
            now_ms,
        );
    }
    Some(facts_of(window.size, &advanced, reached_end, now_ms, env))
}

/// The latest-state facts of the end of a transcript of `size` bytes, to carry in the cache: `previous` carried on over what was appended since when that is no more than a read, else the last read's worth of the transcript from its first whole line, folded from nothing but the calls `cumulative` remembers when it has not read past the start of that window.
fn newer_from(
    ports: &dyn Ports,
    transcript_path: &str,
    size: u64,
    previous: Option<&Newer>,
    cumulative: &TranscriptCache,
) -> Option<Newer> {
    if let Some(previous) = previous
        && previous.offset <= size
        && size - previous.offset <= MAX_TRANSCRIPT_READ_BYTES
    {
        let appended =
            ports.read_range(transcript_path, previous.offset, MAX_TRANSCRIPT_READ_BYTES)?;
        return Some(fold_newer(
            &previous.state,
            &previous.activity,
            &appended.bytes,
            previous.offset,
        ));
    }
    // One byte more than the window is read, so a window that starts exactly on a line is not mistaken for one that starts inside a line.
    let from = size.saturating_sub(MAX_TRANSCRIPT_READ_BYTES + 1);
    let tail = ports.read_range(transcript_path, from, MAX_TRANSCRIPT_READ_BYTES + 1)?;
    let first_line = if from == 0 {
        0
    } else {
        tail.bytes
            .iter()
            .position(|byte| *byte == NEWLINE)
            .map_or(0, |at| at + 1)
    };
    let start = from + first_line as u64;
    if first_line == 0 && from > 0 {
        return None;
    }
    let activity = if cumulative.offset <= start {
        replay_memory_of(&cumulative.activity.latest)
    } else {
        ActivityLatest::default()
    };
    Some(fold_newer(
        &LatestState::default(),
        &activity,
        &tail.bytes[first_line..],
        start,
    ))
}

/// The latest-state facts after the whole lines of `bytes`, which start at `offset`, with where they end.
fn fold_newer(state: &LatestState, activity: &ActivityLatest, bytes: &[u8], offset: u64) -> Newer {
    let (mut state, mut activity) = (state.clone(), activity.clone());
    let consumed = each_record(bytes, |record| {
        state = fold_latest(&state, record);
        activity = fold_activity_latest(&activity, record);
    });
    Newer {
        offset: offset + consumed as u64,
        state,
        activity,
    }
}

impl TranscriptFacts {
    /// The facts as the corpus writes them.
    pub fn to_json(&self) -> Value {
        let mut session = self.session.to_json();
        if let (Some(title), Some(map)) = (&self.session.title, session.as_object_mut()) {
            map.insert("title".to_owned(), json!(title));
        }
        json!({ "bytes": self.bytes, "complete": self.complete, "session": session, "tokens": self.tokens.totals_json(), "activity": self.activity.to_json() })
    }
}

impl TranscriptFacts {
    /// The facts in the shape the elements read: the session's timing and the token totals as they are, and what the session is doing (`tools`, `agents`, `todos`, `skills` and `mcpServers`) beside them.
    pub fn to_context_json(&self) -> Value {
        let mut facts = self.to_json();
        let activity = facts
            .as_object_mut()
            .and_then(|map| map.shift_remove("activity"));
        if let (Some(Value::Object(activity)), Some(map)) = (activity, facts.as_object_mut()) {
            map.extend(activity);
        }
        facts
    }
}
