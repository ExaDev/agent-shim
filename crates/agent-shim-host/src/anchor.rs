//! IANA DST-aware window-opener anchors matching `src/usage/anchor.ts`.

use std::collections::HashSet;
use std::fmt;

use agent_shim_core::config_parse::parse_identity;
use jiff::Timestamp;
use jiff::civil::{Date, Time, Weekday as JiffWeekday};
use jiff::tz::TimeZone;

const MS_PER_SECOND: i64 = 1_000;
const MS_PER_MINUTE: i64 = 60_000;
const MINUTES_PER_HOUR: i32 = 60;
const DAYS_IN_WEEK: usize = 7;
const MS_PER_DAY: i64 = 86_400_000;
const SEARCH_MARGIN_DAYS: i64 = 1;

/// Canonical weekday spellings accepted in anchor specs.
pub const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

/// Anchor CLI syntax string used in help and usage errors.
pub const ANCHOR_SYNTAX: &str = "<days>@<HH:MM>[/<time zone>], where days are daily, weekdays, or weekday names and ranges such as mon,wed or mon-fri, and the zone defaults to the machine's own";

/// A recurring wall-clock schedule for proactive 5-hour window opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    /// Day names from [`WEEKDAYS`] on which this anchor fires.
    pub days: Vec<String>,
    /// Wall-clock `HH:MM` (`00:00`..=`23:59`).
    pub time: String,
    /// Optional IANA time zone name; `None` uses the caller's machine zone.
    pub time_zone: Option<String>,
}

/// Error returned when parsing or evaluating an anchor fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorError(pub String);

impl fmt::Display for AnchorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AnchorError {}

/// Return the machine's IANA time zone name if known.
pub fn machine_time_zone() -> Option<String> {
    TimeZone::system().iana_name().map(str::to_owned)
}

fn load_zone(time_zone: &str) -> Result<TimeZone, AnchorError> {
    TimeZone::get(time_zone)
        .map_err(|_| AnchorError(format!("unknown IANA time zone: {time_zone}")))
}

/// Offset of `time_zone` from UTC at `utc_ms` (in milliseconds, positive east of Greenwich).
pub fn zone_offset_ms(utc_ms: i64, time_zone: &str) -> Result<i64, AnchorError> {
    let zone = load_zone(time_zone)?;
    let whole_sec_ms = utc_ms.div_euclid(MS_PER_SECOND) * MS_PER_SECOND;
    let ts = Timestamp::from_millisecond(whole_sec_ms)
        .map_err(|e| AnchorError(format!("timestamp out of range: {e}")))?;
    Ok(i64::from(zone.to_offset(ts).seconds()) * MS_PER_SECOND)
}

fn weekday_str(day: JiffWeekday) -> &'static str {
    match day {
        JiffWeekday::Monday => "mon",
        JiffWeekday::Tuesday => "tue",
        JiffWeekday::Wednesday => "wed",
        JiffWeekday::Thursday => "thu",
        JiffWeekday::Friday => "fri",
        JiffWeekday::Saturday => "sat",
        JiffWeekday::Sunday => "sun",
    }
}

fn parse_hh_mm(time: &str) -> Result<i32, AnchorError> {
    let bytes = time.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return Err(AnchorError(format!(
            "time \"{time}\" must be written HH:MM"
        )));
    }
    let hours: i32 = time[..2]
        .parse()
        .map_err(|_| AnchorError(format!("time \"{time}\" has invalid hours")))?;
    let minutes: i32 = time[3..]
        .parse()
        .map_err(|_| AnchorError(format!("time \"{time}\" has invalid minutes")))?;
    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
        return Err(AnchorError(format!(
            "time \"{time}\" must be between 00:00 and 23:59"
        )));
    }
    Ok(hours * MINUTES_PER_HOUR + minutes)
}

/// The UTC instant (in epoch milliseconds) a wall-clock date + `minutes_of_day`
/// falls on in `time_zone`, matching `src/usage/anchor.ts`:
///
/// - Skipped wall-clock hour (spring forward) lands at `as_utc - offset_before`,
///   placing it at the equivalent instant after the gap.
/// - Repeated wall-clock hour (fall back) lands on its first showing (`min`).
pub fn wall_time_to_utc_ms(
    date: Date,
    minutes_of_day: i32,
    time_zone: &str,
) -> Result<i64, AnchorError> {
    let midnight_utc = TimeZone::UTC
        .to_timestamp(date.to_datetime(Time::midnight()))
        .map_err(|e| AnchorError(format!("invalid date {date}: {e}")))?
        .as_millisecond();
    let as_utc = midnight_utc + i64::from(minutes_of_day) * MS_PER_MINUTE;
    let offset_before = zone_offset_ms(as_utc - MS_PER_DAY, time_zone)?;
    let offset_after = zone_offset_ms(as_utc + MS_PER_DAY, time_zone)?;

    let mut valid = Vec::with_capacity(2);
    for offset in [offset_before, offset_after] {
        let instant = as_utc - offset;
        if zone_offset_ms(instant, time_zone)? == offset {
            valid.push(instant);
        }
    }
    Ok(if valid.is_empty() {
        as_utc - offset_before
    } else {
        *valid.iter().min().unwrap_or(&(as_utc - offset_before))
    })
}

/// Compute all anchor trigger instants in `(after_ms, upto_ms]`, sorted oldest first.
pub fn anchor_instants(
    anchors: &[Anchor],
    after_ms: i64,
    upto_ms: i64,
    default_time_zone: &str,
) -> Result<Vec<i64>, AnchorError> {
    if upto_ms <= after_ms || anchors.is_empty() {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    for anchor in anchors {
        let tz_name = anchor.time_zone.as_deref().unwrap_or(default_time_zone);
        let zone = load_zone(tz_name)?;
        let minutes = parse_hh_mm(&anchor.time)?;
        let start_ts = Timestamp::from_millisecond(after_ms - SEARCH_MARGIN_DAYS * MS_PER_DAY)
            .map_err(|e| AnchorError(format!("start timestamp out of range: {e}")))?;
        let mut date = zone.to_datetime(start_ts).date();
        loop {
            let instant = wall_time_to_utc_ms(date, minutes, tz_name)?;
            if instant > upto_ms + SEARCH_MARGIN_DAYS * MS_PER_DAY {
                break;
            }
            let wd = weekday_str(date.weekday());
            if instant > after_ms && instant <= upto_ms && anchor.days.iter().any(|day| day == wd) {
                all.push(instant);
            }
            date = date
                .tomorrow()
                .map_err(|e| AnchorError(format!("date overflow: {e}")))?;
        }
    }
    all.sort_unstable();
    Ok(all)
}

/// Return the latest anchor instant in `(max(handled_ms, now_ms - 7 days), now_ms]`,
/// or `None` if no anchor has fallen due since `handled_ms`.
pub fn due_anchor(
    anchors: &[Anchor],
    now_ms: i64,
    handled_ms: i64,
    default_time_zone: &str,
) -> Result<Option<i64>, AnchorError> {
    let since = handled_ms.max(now_ms - 7 * MS_PER_DAY);
    Ok(anchor_instants(anchors, since, now_ms, default_time_zone)?
        .into_iter()
        .last())
}

fn parse_day_item(item: &str) -> Result<Vec<&'static str>, AnchorError> {
    let idx = |name: &str| WEEKDAYS.iter().position(|&d| d == name);
    if let Some((from, to)) = item.split_once('-') {
        let (Some(start), Some(end)) = (idx(from), idx(to)) else {
            return Err(AnchorError(format!(
                "\"{item}\" is not a weekday ({}) or a range such as mon-fri",
                WEEKDAYS.join(", ")
            )));
        };
        let len = ((end + DAYS_IN_WEEK - start) % DAYS_IN_WEEK) + 1;
        Ok((0..len)
            .map(|step| WEEKDAYS[(start + step) % DAYS_IN_WEEK])
            .collect())
    } else if let Some(at) = idx(item) {
        Ok(vec![WEEKDAYS[at]])
    } else {
        Err(AnchorError(format!(
            "\"{item}\" is not a weekday ({}) or a range such as mon-fri",
            WEEKDAYS.join(", ")
        )))
    }
}

/// The name a validated anchor is wrapped in an identity under, which the validator needs and no issue of an anchor mentions.
const WRAPPING_NAME: &str = "fragment";

/// Splits `<days>@<time>[/<zone>]`: days run to the first `@`, the time to the next `/`, and the zone is everything after that `/`; none of the three may be empty or hold a line break.
fn split_anchor(spec: &str) -> Option<(&str, &str, Option<&str>)> {
    let (days, rest) = spec.split_once('@')?;
    let (time, zone) = match rest.split_once('/') {
        Some((time, zone)) => (time, Some(zone)),
        None => (rest, None),
    };
    let present = |part: &str| !part.is_empty() && !part.contains('\n');
    (present(days) && present(time) && zone.is_none_or(present)).then_some((days, time, zone))
}

/// Parse an anchor CLI spec (`<days>@<HH:MM>[/<time zone>]`): the days first, then the whole anchor against the schema an `identity.json` holds it to, so the refusals are the ones the configuration files give.
pub fn parse_anchor(spec: &str) -> Result<Anchor, AnchorError> {
    let Some((days_part, time_part, zone_part)) = split_anchor(spec) else {
        return Err(AnchorError(format!(
            "\"{spec}\" is not an anchor: write <days>@<HH:MM>[/<time zone>], such as mon-fri@06:00 or sat,sun@08:30/Europe/London"
        )));
    };
    let raw_days: Vec<&str> = match days_part {
        "daily" => WEEKDAYS.to_vec(),
        "weekdays" => WEEKDAYS[..5].to_vec(),
        _ => {
            let mut out = Vec::new();
            for item in days_part.split(',') {
                out.extend(parse_day_item(item)?);
            }
            out
        }
    };
    let mut seen = HashSet::new();
    let days: Vec<String> = raw_days
        .into_iter()
        .filter(|day| seen.insert(*day))
        .map(str::to_owned)
        .collect();
    let mut candidate = serde_json::Map::new();
    candidate.insert("days".to_owned(), serde_json::json!(days));
    candidate.insert("time".to_owned(), serde_json::json!(time_part));
    if let Some(zone) = zone_part {
        candidate.insert("timeZone".to_owned(), serde_json::json!(zone));
    }
    let wrapped = serde_json::json!({
        "name": WRAPPING_NAME,
        "anchors": [serde_json::Value::Object(candidate)],
    });
    if let Err(issues) = parse_identity(&wrapped, &|zone| zone_offset_ms(0, zone).is_ok()) {
        let messages: Vec<&str> = issues.iter().map(|issue| issue.message.as_str()).collect();
        return Err(AnchorError(format!(
            "\"{spec}\" is not an anchor: {}",
            messages.join("; ")
        )));
    }
    Ok(Anchor {
        days,
        time: time_part.to_owned(),
        time_zone: zone_part.map(str::to_owned),
    })
}

/// Format an anchor in the canonical spelling [`parse_anchor`] accepts.
pub fn format_anchor(anchor: &Anchor) -> String {
    match &anchor.time_zone {
        Some(tz) => format!("{}@{}/{}", anchor.days.join(","), anchor.time, tz),
        None => format!("{}@{}", anchor.days.join(","), anchor.time),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_ms(iso: &str) -> i64 {
        iso.parse::<Timestamp>().expect("iso").as_millisecond()
    }

    #[test]
    fn an_anchor_is_refused_in_the_words_the_configuration_files_use() {
        // A day that is not one is told before the rest of the anchor is read.
        assert_eq!(
            parse_anchor("sometimes@25:00").unwrap_err().0,
            "\"sometimes\" is not a weekday (mon, tue, wed, thu, fri, sat, sun) or a range such as mon-fri"
        );
        assert_eq!(
            parse_anchor("mon-xyz@08:00").unwrap_err().0,
            "\"mon-xyz\" is not a weekday (mon, tue, wed, thu, fri, sat, sun) or a range such as mon-fri"
        );
        // Without a time, or with a zone nothing follows, it is not an anchor at all.
        for spec in ["bogus", "@08:00", "mon@", "mon@08:00/"] {
            assert_eq!(
                parse_anchor(spec).unwrap_err().0,
                format!(
                    "\"{spec}\" is not an anchor: write <days>@<HH:MM>[/<time zone>], such as mon-fri@06:00 or sat,sun@08:30/Europe/London"
                )
            );
        }
        // Anything else wrong with the whole is what the identity schema says of it.
        for spec in ["mon@25:00", "mon@8:00", "mon@08:00/Mars/Olympus"] {
            let refused = parse_anchor(spec).unwrap_err().0;
            assert!(
                refused.starts_with(&format!("\"{spec}\" is not an anchor: ")),
                "{refused}"
            );
            assert!(!refused.ends_with(": "), "{refused}");
        }
    }

    #[test]
    fn parse_and_format_anchors() {
        let a = parse_anchor("daily@06:00").unwrap();
        assert_eq!(a.days, WEEKDAYS);
        assert_eq!(a.time, "06:00");
        assert_eq!(a.time_zone, None);
        assert_eq!(format_anchor(&a), "mon,tue,wed,thu,fri,sat,sun@06:00");

        let b = parse_anchor("weekdays@09:30/Europe/London").unwrap();
        assert_eq!(b.days, vec!["mon", "tue", "wed", "thu", "fri"]);
        assert_eq!(b.time_zone.as_deref(), Some("Europe/London"));
        assert_eq!(format_anchor(&b), "mon,tue,wed,thu,fri@09:30/Europe/London");

        let wrap = parse_anchor("fri-mon,sun@14:15").unwrap();
        assert_eq!(wrap.days, vec!["fri", "sat", "sun", "mon"]);

        assert!(parse_anchor("bad").is_err());
        assert!(parse_anchor("mon@24:00").is_err());
        assert!(parse_anchor("mon@08:00/").is_err());
        assert!(parse_anchor("mon@08:00/Mars/Olympus").is_err());
        assert!(parse_anchor("foo@08:00").is_err());
    }

    #[test]
    fn spring_forward_gap_and_fall_back_fold_match_ts_semantics() {
        // America/New_York spring forward 2026-03-08: 02:00 jumps to 03:00 (EST -5h -> EDT -4h).
        // Skipped wall time 02:30 lands at asUtc - (-5h) = 07:30Z (= 03:30 EDT).
        let spring = parse_anchor("sun@02:30/America/New_York").unwrap();
        let found_spring = anchor_instants(
            &[spring],
            ts_ms("2026-03-08T00:00:00Z"),
            ts_ms("2026-03-08T23:59:59Z"),
            "UTC",
        )
        .unwrap();
        assert_eq!(found_spring, vec![ts_ms("2026-03-08T07:30:00Z")]);

        // America/New_York fall back 2026-11-01: 01:00..02:00 occurs twice (EDT -4h then EST -5h).
        // First showing at 01:30 EDT = 05:30Z (not 06:30Z).
        let fall = parse_anchor("sun@01:30/America/New_York").unwrap();
        let found_fall = anchor_instants(
            &[fall],
            ts_ms("2026-11-01T00:00:00Z"),
            ts_ms("2026-11-01T23:59:59Z"),
            "UTC",
        )
        .unwrap();
        assert_eq!(found_fall, vec![ts_ms("2026-11-01T05:30:00Z")]);
    }

    #[test]
    fn london_bst_and_due_anchor_seven_day_lookback() {
        let london = parse_anchor("daily@08:00/Europe/London").unwrap();
        let now = ts_ms("2026-07-15T10:00:00Z"); // BST = UTC+1 -> 08:00 BST = 07:00Z
        let due = due_anchor(std::slice::from_ref(&london), now, 0, "UTC").unwrap();
        assert_eq!(due, Some(ts_ms("2026-07-15T07:00:00Z")));

        // Boundary inclusivity: handled_ms == instant is excluded (after_ms, upto_ms].
        assert_eq!(
            due_anchor(&[london], now, ts_ms("2026-07-15T07:00:00Z"), "UTC").unwrap(),
            None
        );

        // Weekly anchor missed 20 days ago is still capped at 7 days lookback, finding 6 days ago.
        let wed = parse_anchor("wed@08:00/UTC").unwrap();
        let later_tue = ts_ms("2026-07-14T12:00:00Z");
        let last_wed = due_anchor(&[wed], later_tue, 0, "UTC").unwrap();
        assert_eq!(last_wed, Some(ts_ms("2026-07-08T08:00:00Z")));
    }
}
