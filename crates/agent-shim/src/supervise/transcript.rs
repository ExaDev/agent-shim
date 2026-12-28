//! Incremental Claude Code transcript follower, `/goal` state tracker, and
//! control-plugin user-turn counter matching `src/supervise/sessionGoal.ts`,
//! `src/supervise/sessionPluginTurns.ts`, and `src/supervise/transcriptFollower.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use super::control::SESSION_CONTROL_PLUGIN_NAME;

const NEWLINE_BYTE: u8 = b'\n';

/// Boxed `Send` future returned by [`TranscriptReadPort`].
pub type TranscriptFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Structured goal state persisted inside a Claude Code transcript (`goal_status` attachment,
/// `src/supervise/sessionGoal.ts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptGoal {
    pub condition: String,
    pub iterations: u64,
    pub last_check: Option<String>,
}

fn goal_status_of(line: &str) -> Option<serde_json::Map<String, Value>> {
    if !line.contains("goal_status") {
        return None;
    }
    let row: Value = serde_json::from_str(line).ok()?;
    let obj = row.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("attachment") {
        return None;
    }
    let attachment = obj.get("attachment")?.as_object()?;
    if attachment.get("type").and_then(Value::as_str) != Some("goal_status") {
        return None;
    }
    attachment.get("condition").and_then(Value::as_str)?;
    Some(attachment.clone())
}

/// Folds one raw JSONL transcript line into the running [`TranscriptGoal`] (`goalAfterLine`).
#[must_use]
pub fn goal_after_line(current: Option<TranscriptGoal>, line: &str) -> Option<TranscriptGoal> {
    let Some(status) = goal_status_of(line) else {
        return current;
    };
    let Some(condition) = status.get("condition").and_then(Value::as_str) else {
        return current;
    };
    if status.get("sentinel") == Some(&Value::Bool(true)) {
        return if status.get("met") == Some(&Value::Bool(true)) {
            None
        } else {
            Some(TranscriptGoal {
                condition: condition.to_owned(),
                iterations: 0,
                last_check: None,
            })
        };
    }
    if status.get("met") == Some(&Value::Bool(true))
        || status.get("failed") == Some(&Value::Bool(true))
    {
        return None;
    }
    if let Some(prev) = &current
        && prev.condition == condition
    {
        let last_check = status
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        return Some(TranscriptGoal {
            condition: prev.condition.clone(),
            iterations: prev.iterations + 1,
            last_check,
        });
    }
    current
}

/// Computes the active goal at the end of a transcript string (`activeGoalOfTranscript`).
#[must_use]
pub fn active_goal_of_transcript(text: &str) -> Option<TranscriptGoal> {
    text.split('\n').fold(None, goal_after_line)
}

/// Metadata for the latest turn submitted by the in-process control plugin as the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginTurnLast {
    pub uuid: String,
    pub text: String,
}

/// Count and latest turn submitted by `agent-shim-control` with `asUser: true` (`PluginTurns`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginTurns {
    pub count: u64,
    pub last: Option<PluginTurnLast>,
}

/// Empty plugin-turns accumulator matching `NO_PLUGIN_TURNS`.
pub const NO_PLUGIN_TURNS: PluginTurns = PluginTurns {
    count: 0,
    last: None,
};

/// Folds one raw JSONL transcript line into [`PluginTurns`] (`pluginTurnsAfterLine`).
#[must_use]
pub fn plugin_turns_after_line(turns: PluginTurns, line: &str) -> PluginTurns {
    if !line.contains(SESSION_CONTROL_PLUGIN_NAME) {
        return turns;
    }
    let Ok(row) = serde_json::from_str::<Value>(line) else {
        return turns;
    };
    let Some(obj) = row.as_object() else {
        return turns;
    };
    if obj.get("type").and_then(Value::as_str) != Some("user") {
        return turns;
    }
    let Some(uuid) = obj.get("uuid").and_then(Value::as_str) else {
        return turns;
    };
    let Some(origin) = obj.get("origin").and_then(Value::as_object) else {
        return turns;
    };
    if origin.get("kind").and_then(Value::as_str) != Some("plugin")
        || origin.get("name").and_then(Value::as_str) != Some(SESSION_CONTROL_PLUGIN_NAME)
        || origin.get("asUser") != Some(&Value::Bool(true))
    {
        return turns;
    }
    let Some(message) = obj.get("message").and_then(Value::as_object) else {
        return turns;
    };
    let Some(content) = message.get("content").and_then(Value::as_str) else {
        return turns;
    };
    PluginTurns {
        count: turns.count + 1,
        last: Some(PluginTurnLast {
            uuid: uuid.to_owned(),
            text: content.to_owned(),
        }),
    }
}

/// Facts extracted incrementally from a Claude Code transcript (`TranscriptFacts`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptFacts {
    pub bridge_session_id: Option<String>,
    pub goal: Option<TranscriptGoal>,
    pub plugin_turns: PluginTurns,
}

/// Asynchronous file reader port used by [`TranscriptFollower`] (`TranscriptReadPort`).
pub trait TranscriptReadPort: Send + Sync {
    /// Returns the file's byte length, or `Ok(None)` when missing (`ENOENT`).
    fn size_of<'a>(&'a self, path: &'a str) -> TranscriptFuture<'a, io::Result<Option<u64>>>;
    /// Reads bytes in `[start, end)`.
    fn read_range<'a>(
        &'a self,
        path: &'a str,
        start: u64,
        end: u64,
    ) -> TranscriptFuture<'a, io::Result<Vec<u8>>>;
}

/// Blocking-pool real implementation of [`TranscriptReadPort`] (`realTranscriptReadPort`).
#[derive(Clone, Copy, Debug, Default)]
pub struct RealTranscriptReadPort;

impl TranscriptReadPort for RealTranscriptReadPort {
    fn size_of<'a>(&'a self, path: &'a str) -> TranscriptFuture<'a, io::Result<Option<u64>>> {
        let owned = path.to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || match std::fs::metadata(&owned) {
                Ok(meta) => Ok(Some(meta.len())),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            })
            .await
            .map_err(|err| io::Error::other(format!("transcript stat task failed: {err}")))?
        })
    }

    fn read_range<'a>(
        &'a self,
        path: &'a str,
        start: u64,
        end: u64,
    ) -> TranscriptFuture<'a, io::Result<Vec<u8>>> {
        let owned = path.to_owned();
        Box::pin(async move {
            if end <= start {
                return Ok(Vec::new());
            }
            let len = end - start;
            tokio::task::spawn_blocking(move || {
                let mut file = std::fs::File::open(&owned)?;
                file.seek(SeekFrom::Start(start))?;
                let capacity = usize::try_from(len).unwrap_or(65_536);
                let mut buf = Vec::with_capacity(capacity);
                file.take(len).read_to_end(&mut buf)?;
                Ok(buf)
            })
            .await
            .map_err(|err| io::Error::other(format!("transcript read task failed: {err}")))?
        })
    }
}

fn bridge_session_id_of_line(line: &str) -> Option<String> {
    if !line.contains("\"bridge-session\"") {
        return None;
    }
    let row: Value = serde_json::from_str(line).ok()?;
    let obj = row.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("bridge-session") {
        return None;
    }
    obj.get("bridgeSessionId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn facts_after_line(facts: TranscriptFacts, line: &str) -> TranscriptFacts {
    let bridge_session_id = bridge_session_id_of_line(line).or(facts.bridge_session_id);
    let goal = goal_after_line(facts.goal, line);
    let plugin_turns = plugin_turns_after_line(facts.plugin_turns, line);
    TranscriptFacts {
        bridge_session_id,
        goal,
        plugin_turns,
    }
}

#[derive(Clone, Debug, Default)]
struct Followed {
    size: u64,
    carry: Vec<u8>,
    facts: TranscriptFacts,
}

/// The most bytes read and scanned before giving way to the other tasks of the thread, so the first read of a long transcript does not hold them up.
const CHUNK_BYTES: u64 = 1024 * 1024;

/// Incremental per-path transcript reader caching byte offsets and incomplete trailing bytes
/// (`createTranscriptFollower`).
///
/// Reads of one path run one after another, so callers that ask together share the first one's scan and the rest only look at the size; reads of different paths do not wait for each other.
pub struct TranscriptFollower {
    port: Arc<dyn TranscriptReadPort>,
    chunk_bytes: u64,
    followed: Mutex<HashMap<String, Arc<Mutex<Followed>>>>,
}

impl TranscriptFollower {
    /// Creates a follower backed by `port`.
    #[must_use]
    pub fn new(port: Arc<dyn TranscriptReadPort>) -> Self {
        Self::with_chunk_bytes(port, CHUNK_BYTES)
    }

    /// Creates a follower that reads at most `chunk_bytes` at a time.
    ///
    /// # Panics
    ///
    /// When `chunk_bytes` is zero, which could never reach the end of a file.
    #[must_use]
    pub fn with_chunk_bytes(port: Arc<dyn TranscriptReadPort>, chunk_bytes: u64) -> Self {
        assert!(chunk_bytes > 0, "a chunk holds at least one byte");
        Self {
            port,
            chunk_bytes,
            followed: Mutex::new(HashMap::new()),
        }
    }

    /// Reads any bytes appended to `path` since the previous call and returns updated facts,
    /// or `Ok(None)` when the file does not exist (`factsOf`).
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if querying file size or reading appended ranges fails for reasons
    /// other than `NotFound`; what was known before the call is then kept, and the next call reads the same range again.
    pub async fn facts_of(&self, path: &str) -> io::Result<Option<TranscriptFacts>> {
        let entry = Arc::clone(
            self.followed
                .lock()
                .await
                .entry(path.to_owned())
                .or_default(),
        );
        let mut known = entry.lock().await;
        let Some(size) = self.port.size_of(path).await? else {
            *known = Followed::default();
            self.followed.lock().await.remove(path);
            return Ok(None);
        };
        if size == known.size {
            return Ok(Some(known.facts.clone()));
        }
        let mut next = if size > known.size {
            known.clone()
        } else {
            Followed::default()
        };
        while next.size < size {
            let end = size.min(next.size.saturating_add(self.chunk_bytes));
            let chunk = self.port.read_range(path, next.size, end).await?;
            if chunk.is_empty() {
                break;
            }
            next.size += chunk.len() as u64;
            // Only complete lines are decoded: the bytes after the last line break wait for the next chunk, so a character or a row split between two reads is never read in halves.
            if let Some(last_break) = chunk.iter().rposition(|&byte| byte == NEWLINE_BYTE) {
                let mut complete = std::mem::take(&mut next.carry);
                complete.extend_from_slice(&chunk[..last_break]);
                next.carry.extend_from_slice(&chunk[last_break + 1..]);
                next.facts = String::from_utf8_lossy(&complete)
                    .split('\n')
                    .fold(std::mem::take(&mut next.facts), facts_after_line);
            } else {
                next.carry.extend_from_slice(&chunk);
            }
            if next.size < size {
                tokio::task::yield_now().await;
            }
        }
        *known = next;
        Ok(Some(known.facts.clone()))
    }

    /// Drops cached offset and facts for `path`.
    pub async fn forget(&self, path: &str) {
        self.followed.lock().await.remove(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// A file in memory that records the ranges read from it.
    #[derive(Default)]
    struct Memory {
        bytes: StdMutex<Vec<u8>>,
        reads: StdMutex<Vec<(u64, u64)>>,
    }

    impl TranscriptReadPort for Memory {
        fn size_of<'a>(&'a self, _: &'a str) -> TranscriptFuture<'a, io::Result<Option<u64>>> {
            Box::pin(async { Ok(Some(self.bytes.lock().expect("bytes").len() as u64)) })
        }

        fn read_range<'a>(
            &'a self,
            _: &'a str,
            start: u64,
            end: u64,
        ) -> TranscriptFuture<'a, io::Result<Vec<u8>>> {
            Box::pin(async move {
                self.reads.lock().expect("reads").push((start, end));
                tokio::task::yield_now().await;
                let range = usize::try_from(start).expect("a small file")
                    ..usize::try_from(end).expect("a small file");
                Ok(self.bytes.lock().expect("bytes")[range].to_vec())
            })
        }
    }

    fn row(bridge: &str) -> String {
        format!(
            "{{\"type\":\"bridge-session\",\"note\":\"é世\",\"bridgeSessionId\":\"{bridge}\"}}\n"
        )
    }

    fn on_a_runtime(work: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
            .block_on(work);
    }

    #[test]
    fn every_chunk_size_reads_the_same_facts() {
        let text = format!("{}{}{}", row("cse_1"), "{}\n", row("cse_2"));
        for chunk in 1..=text.len() as u64 + 1 {
            let memory = Arc::new(Memory::default());
            *memory.bytes.lock().expect("bytes") = text.clone().into_bytes();
            let follower = TranscriptFollower::with_chunk_bytes(
                Arc::clone(&memory) as Arc<dyn TranscriptReadPort>,
                chunk,
            );
            on_a_runtime(async {
                let facts = follower.facts_of("t").await.expect("reads").expect("held");
                assert_eq!(facts.bridge_session_id.as_deref(), Some("cse_2"), "{chunk}");
            });
            assert!(
                memory
                    .reads
                    .lock()
                    .expect("reads")
                    .iter()
                    .all(|(start, end)| end - start <= chunk)
            );
        }
    }

    #[test]
    fn callers_that_ask_together_share_one_scan() {
        let memory = Arc::new(Memory::default());
        *memory.bytes.lock().expect("bytes") = row("cse_1").into_bytes();
        let follower = TranscriptFollower::new(Arc::clone(&memory) as Arc<dyn TranscriptReadPort>);
        on_a_runtime(async {
            let (first, second, third) = tokio::join!(
                follower.facts_of("t"),
                follower.facts_of("t"),
                follower.facts_of("t")
            );
            let first = first.expect("reads");
            assert!(first.is_some());
            assert_eq!(first, second.expect("reads"));
            assert_eq!(first, third.expect("reads"));
        });
        assert_eq!(memory.reads.lock().expect("reads").len(), 1);
    }
}
