//! A wall-clock time as `Intl.DateTimeFormat` writes it in a locale and a time zone.

use std::fmt;

use icu_calendar::Date;
use icu_datetime::DateTimeFormatter;
use icu_datetime::fieldsets::{MD, T};
use icu_datetime::options::TimePrecision;
use icu_locale::Locale;
use icu_locale::extensions::unicode::{key, value};
use icu_time::{DateTime, Time};
use jiff::Timestamp;
use jiff::tz::TimeZone;

/// The hour cycle a wall-clock time is written in: `Auto` leaves it to the locale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HourCycle {
    Auto,
    H11,
    H12,
    H23,
    H24,
}

impl HourCycle {
    /// The cycle `name` names (`auto`, `h11`, `h12`, `h23` or `h24`), or `None` for any other text.
    pub fn named(name: &str) -> Option<Self> {
        Some(match name {
            "auto" => Self::Auto,
            "h11" => Self::H11,
            "h12" => Self::H12,
            "h23" => Self::H23,
            "h24" => Self::H24,
            _ => return None,
        })
    }
}

/// Where and how the machine tells the time: the BCP 47 locale its times are written in and the IANA time zone they are told in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WallClock {
    pub locale: String,
    pub time_zone: String,
}

/// Why a time could not be written: the locale or the time zone is not one that exists, or the instant is not a date.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClockError(pub String);

impl fmt::Display for ClockError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The civil date and time of an instant in a zone.
struct Civil {
    year: i32,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
}

fn civil_of(at_ms: f64, zone: &TimeZone) -> Result<Civil, ClockError> {
    if !at_ms.is_finite() {
        return Err(ClockError("Invalid time value".to_owned()));
    }
    let timestamp = Timestamp::from_millisecond(at_ms.trunc() as i64)
        .map_err(|error| ClockError(error.to_string()))?;
    let local = zone.to_datetime(timestamp);
    let year = i32::from(local.year());
    let (month, day) = (local.month().unsigned_abs(), local.day().unsigned_abs());
    let (hour, minute, second) = (
        local.hour().unsigned_abs(),
        local.minute().unsigned_abs(),
        local.second().unsigned_abs(),
    );
    Ok(Civil {
        year,
        month,
        day,
        hour,
        minute,
        second,
    })
}

fn locale_with(tag: &str, cycle: HourCycle) -> Result<Locale, ClockError> {
    let mut locale: Locale = tag
        .parse()
        .map_err(|_| ClockError(format!("Incorrect locale information provided: {tag}")))?;
    let hc = match cycle {
        HourCycle::Auto => return Ok(locale),
        HourCycle::H11 => value!("h11"),
        HourCycle::H12 => value!("h12"),
        HourCycle::H23 => value!("h23"),
        // ICU4X has no cycle that counts midnight as 24; the 24-hour cycle is the nearest it has.
        HourCycle::H24 => value!("h23"),
    };
    locale.extensions.unicode.keywords.set(key!("hc"), hc);
    Ok(locale)
}

fn icu_date_time(civil: &Civil) -> Result<DateTime<icu_calendar::Iso>, ClockError> {
    let date = Date::try_new_iso(civil.year, civil.month, civil.day)
        .map_err(|error| ClockError(error.to_string()))?;
    let time = Time::try_new(civil.hour, civil.minute, civil.second, 0)
        .map_err(|error| ClockError(error.to_string()))?;
    Ok(DateTime { date, time })
}

/// The narrow no-break space ICU puts before a day period, which V8 replaces with an ordinary space in every time it writes, so a time here is written as `Intl.DateTimeFormat` writes it.
const NARROW_NO_BREAK_SPACE: char = '\u{202f}';

/// `at_ms` as a wall-clock time in the locale and time zone of `clock`: the locale's own short time (with seconds when asked), and the day's short month and number before it when the day is not `now_ms`'s own, so a time more than a day away is never mistaken for one today.
pub fn format_wall_clock(
    at_ms: f64,
    now_ms: f64,
    clock: &WallClock,
    seconds: bool,
    cycle: HourCycle,
) -> Result<String, ClockError> {
    let zone = TimeZone::get(&clock.time_zone)
        .map_err(|_| ClockError(format!("Invalid time zone specified: {}", clock.time_zone)))?;
    let at = civil_of(at_ms, &zone)?;
    let locale = locale_with(&clock.locale, cycle)?;
    let precision = if seconds {
        TimePrecision::Second
    } else {
        TimePrecision::Minute
    };
    let time_formatter = DateTimeFormatter::try_new(
        locale.clone().into(),
        T::short().with_time_precision(precision),
    )
    .map_err(|error| ClockError(error.to_string()))?;
    let time = time_formatter
        .format(&icu_date_time(&at)?)
        .to_string()
        .replace(NARROW_NO_BREAK_SPACE, " ");
    let now = civil_of(now_ms, &zone)?;
    if (at.year, at.month, at.day) == (now.year, now.month, now.day) {
        return Ok(time);
    }
    let day_formatter = DateTimeFormatter::try_new(locale.into(), MD::medium())
        .map_err(|error| ClockError(error.to_string()))?;
    Ok(format!(
        "{} {time}",
        day_formatter
            .format(&icu_date_time(&at)?)
            .to_string()
            .replace(NARROW_NO_BREAK_SPACE, " ")
    ))
}

/// The calendar day `at_ms` falls on in the zone `time_zone`, written `YYYY-MM-DD`, so a day's total starts again at the person's own midnight and not at UTC's.
pub fn local_day(at_ms: f64, time_zone: &str) -> Result<String, ClockError> {
    let zone = TimeZone::get(time_zone)
        .map_err(|_| ClockError(format!("Invalid time zone specified: {time_zone}")))?;
    let civil = civil_of(at_ms, &zone)?;
    Ok(format!(
        "{:04}-{:02}-{:02}",
        civil.year, civil.month, civil.day
    ))
}

/// Whether `name` is an IANA time zone this build's database knows.
pub fn is_time_zone(name: &str) -> bool {
    TimeZone::get(name).is_ok()
}
