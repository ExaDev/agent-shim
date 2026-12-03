//! How long a session has run and how long ago something happened.

use std::collections::BTreeMap;

use crate::messages::translate;

const MS_PER_SECOND: f64 = 1_000.0;
const SECONDS_PER_MINUTE: f64 = 60.0;
const MINUTES_PER_HOUR: f64 = 60.0;
const HOURS_PER_DAY: f64 = 24.0;

/// How long a session has run: `<1m`, `5m`, `1h 5m`.
pub fn format_elapsed(ms: f64) -> String {
    let minutes = (ms / (MS_PER_SECOND * SECONDS_PER_MINUTE)).floor();
    if minutes < 1.0 {
        return "<1m".to_owned();
    }
    if minutes < MINUTES_PER_HOUR {
        return format!("{minutes}m");
    }
    format!(
        "{}h {}m",
        (minutes / MINUTES_PER_HOUR).floor(),
        minutes % MINUTES_PER_HOUR
    )
}

/// How long something has run, to the second: `<1s`, `12s`, `1m 5s`, `1h 5m`.
pub fn format_span(ms: f64) -> String {
    if ms < MS_PER_SECOND {
        return "<1s".to_owned();
    }
    let seconds = (ms / MS_PER_SECOND).floor();
    if seconds < SECONDS_PER_MINUTE {
        return format!("{seconds}s");
    }
    let minutes = (seconds / SECONDS_PER_MINUTE).floor();
    if minutes < MINUTES_PER_HOUR {
        return format!("{minutes}m {}s", seconds % SECONDS_PER_MINUTE);
    }
    format!(
        "{}h {}m",
        (minutes / MINUTES_PER_HOUR).floor(),
        minutes % MINUTES_PER_HOUR
    )
}

fn two_units(larger: f64, smaller: f64, larger_unit: &str, smaller_unit: &str) -> String {
    if smaller > 0.0 {
        format!("{larger}{larger_unit} {smaller}{smaller_unit}")
    } else {
        format!("{larger}{larger_unit}")
    }
}

/// How long ago something happened, given the time since: the language's `just now` for a time that has not come yet, then `12s ago`, `5m ago`, `2h 5m ago`, `3d 4h ago`.
pub fn format_ago(ms: f64, language: &str) -> String {
    let ago = |value: String| {
        translate(
            language,
            "time.ago",
            &BTreeMap::from([("value".to_owned(), value)]),
        )
        .unwrap_or_default()
    };
    if ms < 0.0 {
        return translate(language, "time.justNow", &BTreeMap::new()).unwrap_or_default();
    }
    let seconds = (ms / MS_PER_SECOND).floor();
    if seconds < SECONDS_PER_MINUTE {
        return ago(format!("{seconds}s"));
    }
    let minutes = (seconds / SECONDS_PER_MINUTE).floor();
    if minutes < MINUTES_PER_HOUR {
        return ago(format!("{minutes}m"));
    }
    let hours = (minutes / MINUTES_PER_HOUR).floor();
    if hours < HOURS_PER_DAY {
        return ago(two_units(hours, minutes % MINUTES_PER_HOUR, "h", "m"));
    }
    ago(two_units(
        (hours / HOURS_PER_DAY).floor(),
        hours % HOURS_PER_DAY,
        "d",
        "h",
    ))
}
