//! Reading an ISO 8601 timestamp as milliseconds since the epoch.

const MS_PER_SECOND: f64 = 1000.0;
const SECONDS_PER_DAY: f64 = 86_400.0;
const SECONDS_PER_HOUR: f64 = 3600.0;
const SECONDS_PER_MINUTE: f64 = 60.0;
const DAYS_PER_COMMON_YEAR: i64 = 365;

/// The days from 1970-01-01 to the given civil date, or None when the day does not exist in its month.
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let in_month = *month_days.get(usize::try_from(month - 1).ok()?)?;
    if !(1..=in_month).contains(&day) {
        return None;
    }
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year.rem_euclid(400);
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era =
        year_of_era * DAYS_PER_COMMON_YEAR + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

/// `digits` as a number when it is exactly `width` ASCII digits.
fn fixed(digits: &str, width: usize) -> Option<i64> {
    (digits.len() == width && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// A timestamp of the forms Claude Code writes and ECMAScript's `Date.parse` reads the same way: a date alone (UTC), or a date and time ending in `Z` or a `+hh:mm` offset. A time with no zone is local time to ECMAScript and is not read here, nor are the forms outside ISO 8601 that the engines accept; those are None.
pub fn parse_iso_ms(text: &str) -> Option<f64> {
    let (date, rest) = text
        .split_once('T')
        .map_or((text, None), |(date, rest)| (date, Some(rest)));
    let mut parts = date.split('-');
    let (year, month, day) = (
        fixed(parts.next()?, 4)?,
        fixed(parts.next()?, 2)?,
        fixed(parts.next()?, 2)?,
    );
    if parts.next().is_some() {
        return None;
    }
    let mut seconds = days_from_civil(year, month, day)? as f64 * SECONDS_PER_DAY;
    let mut fraction_ms = 0.0;
    if let Some(rest) = rest {
        let (clock, offset_seconds) = if let Some(clock) = rest.strip_suffix('Z') {
            (clock, 0.0)
        } else {
            let at = rest.rfind(['+', '-'])?;
            let (clock, zone) = rest.split_at(at);
            let (hours, minutes) = zone.get(1..)?.split_once(':')?;
            let magnitude = fixed(hours, 2)? as f64 * SECONDS_PER_HOUR
                + fixed(minutes, 2)? as f64 * SECONDS_PER_MINUTE;
            (
                clock,
                if zone.starts_with('-') {
                    -magnitude
                } else {
                    magnitude
                },
            )
        };
        let (hms, fraction) = clock
            .split_once('.')
            .map_or((clock, None), |(hms, fraction)| (hms, Some(fraction)));
        let mut fields = hms.split(':');
        let (hours, minutes) = (fixed(fields.next()?, 2)?, fixed(fields.next()?, 2)?);
        let whole_seconds = fields.next().map_or(Some(0), |field| fixed(field, 2))?;
        if fields.next().is_some() || hours > 23 || minutes > 59 || whole_seconds > 59 {
            return None;
        }
        if let Some(fraction) = fraction {
            if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let milliseconds: String = fraction.chars().chain("000".chars()).take(3).collect();
            fraction_ms = milliseconds.parse::<f64>().ok()?;
        }
        seconds += hours as f64 * SECONDS_PER_HOUR
            + minutes as f64 * SECONDS_PER_MINUTE
            + whole_seconds as f64
            - offset_seconds;
    }
    Some(seconds * MS_PER_SECOND + fraction_ms)
}
