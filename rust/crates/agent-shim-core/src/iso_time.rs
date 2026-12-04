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

/// The civil date of a day count from 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The latest instant a JavaScript `Date` holds, in milliseconds either side of the epoch.
const MAX_DATE_MS: f64 = 8.64e15;

/// The ISO 8601 form of an instant `ms` milliseconds after the epoch, as `Date.prototype.toISOString` writes it (a year outside 0 to 9999 as a signed six-digit one), or None when it lies beyond the range a `Date` holds or is not a number.
pub fn iso_of(ms: f64) -> Option<String> {
    if !ms.is_finite() || ms.abs() > MAX_DATE_MS {
        return None;
    }
    let whole = ms.trunc() as i64;
    let days = whole.div_euclid(86_400_000);
    let of_day = whole.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let year_text = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    Some(format!(
        "{year_text}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1000 % 60,
        of_day % 1000
    ))
}
