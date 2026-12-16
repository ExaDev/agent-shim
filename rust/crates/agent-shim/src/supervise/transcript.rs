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

/// Incremental per-path transcript reader caching byte offsets and incomplete trailing bytes
/// (`createTranscriptFollower`).
pub struct TranscriptFollower {
    port: Arc<dyn TranscriptReadPort>,
    followed: Mutex<HashMap<String, Followed>>,
}

impl TranscriptFollower {
    /// Creates a follower backed by `port`.
    #[must_use]
    pub fn new(port: Arc<dyn TranscriptReadPort>) -> Self {
        Self {
            port,
            followed: Mutex::new(HashMap::new()),
        }
    }

    /// Reads any bytes appended to `path` since the previous call and returns updated facts,
    /// or `Ok(None)` when the file does not exist (`factsOf`).
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if querying file size or reading appended ranges fails for reasons
    /// other than `NotFound`.
    pub async fn facts_of(&self, path: &str) -> io::Result<Option<TranscriptFacts>> {
        let mut cache = self.followed.lock().await;
        let Some(size) = self.port.size_of(path).await? else {
            cache.remove(path);
            return Ok(None);
        };
        let known = cache.get(path).cloned();
        let from = match known {
            Some(entry) if size >= entry.size => entry,
            _ => Followed::default(),
        };
        if size == from.size {
            return Ok(Some(from.facts));
        }
        let appended = self.port.read_range(path, from.size, size).await?;
        let mut bytes = Vec::with_capacity(from.carry.len() + appended.len());
        bytes.extend_from_slice(&from.carry);
        bytes.extend_from_slice(&appended);

        let (complete, carry) = match bytes.iter().rposition(|&b| b == NEWLINE_BYTE) {
            None => (&[][..], bytes),
            Some(last_break) => (&bytes[..last_break], bytes[last_break + 1..].to_vec()),
        };

        let facts = if complete.is_empty() {
            from.facts
        } else {
            let text = String::from_utf8_lossy(complete);
            text.split('\n').fold(from.facts, facts_after_line)
        };
        cache.insert(
            path.to_owned(),
            Followed {
                size,
                carry,
                facts: facts.clone(),
            },
        );
        Ok(Some(facts))
    }

    /// Drops cached offset and facts for `path`.
    pub async fn forget(&self, path: &str) {
        self.followed.lock().await.remove(path);
    }
}
