//! Today's spend across every session seen on this machine, kept as one file per session per local day under the statusline's state directory.

use serde_json::Value;

use crate::cache_file::read_state_text;
use crate::json_read::{required, strict};
use crate::path_join::join_path;
use crate::ports::Ports;

/// The directory of the statusline's state directory that holds the ledger: one directory per local calendar day, and in it one file per session.
pub const DAILY_LEDGER_DIRECTORY: &str = "daily-cost";
const HOURS_PER_DAY: f64 = 24.0;
const MS_PER_HOUR: f64 = 3_600_000.0;
/// A session unseen for this long is a new one to the ledger: spend since it was last drawn is not carried into a new day.
const SESSION_MAX_AGE_MS: f64 = HOURS_PER_DAY * MS_PER_HOUR;
/// An entry's last-seen time is refreshed at most this often when nothing else about it changed, so a render that adds nothing does not rewrite the file.
const LAST_SEEN_REFRESH_MS: f64 = SESSION_MAX_AGE_MS / HOURS_PER_DAY;
const MAX_SESSION_ID_CHARS: usize = 128;

/// Where a figure came from: the client's own, or the door's estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CostSource {
    Native,
    Estimate,
}

impl CostSource {
    fn name(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Estimate => "estimate",
        }
    }
}

/// A session's cost and where it came from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DailyCost {
    pub usd: f64,
    pub source: CostSource,
}

/// One session's account on one day: the cost when the session was first seen, so only what it spent afterwards counts for the day; the highest cost seen since; where the figures came from; and when it was last seen.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Entry {
    baseline_usd: f64,
    total_usd: f64,
    source: CostSource,
    seen_at_ms: f64,
}

/// Whether `id` is a client session id: 1 to 128 letters, digits, dots, hyphens and underscores, starting with a letter or a digit.
pub fn is_client_session_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && id.chars().count() <= MAX_SESSION_ID_CHARS
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

/// Whether `name` is a day directory: four digits, a hyphen, two digits, a hyphen and two digits.
fn is_day_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(at, byte)| {
            if at == 4 || at == 7 {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
}

fn is_entry_file(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(is_client_session_id)
}

/// The entry a file holds, or `None` when there is none or it is not one. A damaged file is read as none and not reported.
fn parse_entry(text: Option<String>) -> Option<Entry> {
    let value: Value = serde_json::from_str(&text?).ok()?;
    let map = strict(&value, &["baselineUsd", "totalUsd", "source", "seenAtMs"])?;
    let usd = |value: &Value| value.as_f64().filter(|usd| *usd >= 0.0);
    let source = match required(map, "source", crate::json_read::text)?.as_str() {
        "native" => CostSource::Native,
        "estimate" => CostSource::Estimate,
        _ => return None,
    };
    let seen_at_ms = required(map, "seenAtMs", crate::json_read::number)
        .filter(|at| *at > 0.0 && at.fract() == 0.0)?;
    Some(Entry {
        baseline_usd: required(map, "baselineUsd", usd)?,
        total_usd: required(map, "totalUsd", usd)?,
        source,
        seen_at_ms,
    })
}

impl Entry {
    /// The entry as `JSON.stringify` writes it: the keys in the order the schema names them and whole numbers without a fraction.
    fn to_text(self) -> String {
        let number = crate::numbers::js_number_string;
        format!(
            "{{\"baselineUsd\":{},\"totalUsd\":{},\"source\":\"{}\",\"seenAtMs\":{}}}",
            number(self.baseline_usd),
            number(self.total_usd),
            self.source.name(),
            number(self.seen_at_ms)
        )
    }
}

/// The entry a render at `now_ms` leaves for the session, and whether it differs from the `existing` one. A session first seen today starts from its figure then, except that one drawn on the day before, within the last day, with the same source, starts from the total it had then.
fn advance(
    existing: Option<Entry>,
    carried: Option<Entry>,
    cost: DailyCost,
    now_ms: f64,
) -> Option<(Entry, bool)> {
    let Some(existing) = existing else {
        let carry = carried
            .filter(|carried| {
                carried.source == cost.source && now_ms - carried.seen_at_ms <= SESSION_MAX_AGE_MS
            })
            .map(|carried| carried.total_usd);
        let baseline_usd = carry.unwrap_or(cost.usd);
        return Some((
            Entry {
                baseline_usd,
                total_usd: baseline_usd.max(cost.usd),
                source: cost.source,
                seen_at_ms: now_ms,
            },
            true,
        ));
    };
    if existing.source != cost.source {
        return None;
    }
    if cost.usd > existing.total_usd || now_ms - existing.seen_at_ms >= LAST_SEEN_REFRESH_MS {
        return Some((
            Entry {
                total_usd: existing.total_usd.max(cost.usd),
                seen_at_ms: now_ms,
                ..existing
            },
            true,
        ));
    }
    Some((existing, false))
}

/// Today's spend across every session that has been seen on this machine, or `None` while none has: folds the session's cost into its own file for the day and returns what the day's sessions have spent since each was first seen. Each session writes only its own file, so sessions drawing at the same moment never overwrite one another. `today` is the local calendar day of `now_ms`.
pub fn record_daily_spend(
    ports: &dyn Ports,
    now_ms: f64,
    today: &str,
    session_id: Option<&str>,
    cost: Option<DailyCost>,
) -> Option<f64> {
    let root = join_path(&ports.state_directory(), DAILY_LEDGER_DIRECTORY);
    let mut days: Vec<String> = ports
        .list_directory(&root)
        .into_iter()
        .flatten()
        .filter(|name| is_day_name(name))
        .collect();
    days.sort();
    let previous = days.iter().rfind(|day| day.as_str() < today).cloned();
    for day in &days {
        if day.as_str() < today && Some(day) != previous.as_ref() {
            ports.remove_path(&join_path(&root, day));
        }
    }
    let today_directory = join_path(&root, today);
    if let (Some(id), Some(cost)) = (session_id, cost)
        && is_client_session_id(id)
    {
        let file = join_path(&today_directory, &format!("{id}.json"));
        let carried = previous.and_then(|day| {
            parse_entry(read_state_text(
                ports,
                &join_path(&join_path(&root, &day), &format!("{id}.json")),
            ))
        });
        if let Some((entry, true)) = advance(
            parse_entry(read_state_text(ports, &file)),
            carried,
            cost,
            now_ms,
        ) {
            ports.write_text(&file, &format!("{}\n", entry.to_text()));
        }
    }
    let entries: Vec<Entry> = ports
        .list_directory(&today_directory)
        .into_iter()
        .flatten()
        .filter(|name| is_entry_file(name))
        .filter_map(|name| parse_entry(read_state_text(ports, &join_path(&today_directory, &name))))
        .collect();
    if entries.is_empty() {
        None
    } else {
        Some(entries.iter().fold(0.0, |sum, entry| {
            sum + (entry.total_usd - entry.baseline_usd)
        }))
    }
}
