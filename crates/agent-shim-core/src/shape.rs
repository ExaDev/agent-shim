//! Checking that a JSON value has the shape a schema describes, with the same answers the TypeScript's Zod schemas give for the shapes this project defines: which values are accepted, never the wording of why one is not.

use serde_json::{Map, Value};

/// How a number is bounded.
#[derive(Clone, Copy, Debug)]
pub enum Bound {
    None,
    /// `>= 0`.
    NonNegative,
    /// `> 0`.
    Positive,
}

/// One field of an object shape.
#[derive(Debug)]
pub struct Field {
    pub name: &'static str,
    pub shape: &'static Shape,
    pub required: bool,
}

/// What a value must be.
#[derive(Debug)]
pub enum Shape {
    /// Any value at all (`z.unknown()`).
    Any,
    Text,
    Boolean,
    /// A finite number, as bounded; a whole number within the range a double holds exactly when `whole`.
    Number {
        whole: bool,
        bound: Bound,
    },
    /// An ISO 8601 instant in UTC with seconds, as `z.iso.datetime()` reads one.
    Instant,
    /// The number written as the literal.
    Literal(f64),
    /// One of the given texts.
    OneOf(&'static [&'static str]),
    /// A list whose every member has the shape.
    List(&'static Shape),
    /// An object with any text keys whose every value has the shape.
    Record(&'static Shape),
    /// An object with exactly these fields (and no others).
    Strict(&'static [Field]),
    /// A text that is one of a pattern's matches, decided by a function.
    TextWhere(fn(&str) -> bool),
}

/// A required field.
pub const fn req(name: &'static str, shape: &'static Shape) -> Field {
    Field {
        name,
        shape,
        required: true,
    }
}

/// A field that may be left out.
pub const fn opt(name: &'static str, shape: &'static Shape) -> Field {
    Field {
        name,
        shape,
        required: false,
    }
}

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

fn is_leap(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn digits(text: &str, count: usize) -> Option<u32> {
    (text.len() == count && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// `value` as `z.iso.datetime()` reads it: `YYYY-MM-DDTHH:MM:SS`, an optional fraction of one digit or more, and `Z`, on a day that exists.
pub fn is_instant(value: &str) -> bool {
    let Some((date, rest)) = value.split_once('T') else {
        return false;
    };
    let mut parts = date.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let (Some(year), Some(month), Some(day)) = (digits(year, 4), digits(month, 2), digits(day, 2))
    else {
        return false;
    };
    let longest = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(year) {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    if !(1..=longest).contains(&day) {
        return false;
    }
    let Some(clock) = rest.strip_suffix('Z') else {
        return false;
    };
    let (whole, fraction) = clock
        .split_once('.')
        .map_or((clock, None), |(whole, fraction)| (whole, Some(fraction)));
    if fraction.is_some_and(|digits| {
        digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return false;
    }
    let mut time = whole.split(':');
    let (Some(hours), Some(minutes), Some(seconds), None) =
        (time.next(), time.next(), time.next(), time.next())
    else {
        return false;
    };
    matches!((digits(hours, 2), digits(minutes, 2), digits(seconds, 2)), (Some(hours), Some(minutes), Some(seconds)) if hours <= 23 && minutes <= 59 && seconds <= 59)
}

fn number_holds(value: &Value, whole: bool, bound: Bound) -> bool {
    let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
        return false;
    };
    if whole && (number.fract() != 0.0 || number.abs() > MAX_SAFE_INTEGER) {
        return false;
    }
    match bound {
        Bound::None => true,
        Bound::NonNegative => number >= 0.0,
        Bound::Positive => number > 0.0,
    }
}

fn object_holds(object: &Map<String, Value>, fields: &[Field]) -> bool {
    object
        .keys()
        .all(|key| fields.iter().any(|field| field.name == key))
        && fields.iter().all(|field| match object.get(field.name) {
            Some(value) => holds(value, field.shape),
            None => !field.required,
        })
}

/// Whether `value` has the shape.
pub fn holds(value: &Value, shape: &Shape) -> bool {
    match shape {
        Shape::Any => true,
        Shape::Text => value.is_string(),
        Shape::Boolean => value.is_boolean(),
        Shape::Number { whole, bound } => number_holds(value, *whole, *bound),
        Shape::Instant => value.as_str().is_some_and(is_instant),
        Shape::Literal(expected) => value.as_f64().is_some_and(|number| number == *expected),
        Shape::OneOf(names) => value.as_str().is_some_and(|text| names.contains(&text)),
        Shape::List(member) => value
            .as_array()
            .is_some_and(|list| list.iter().all(|item| holds(item, member))),
        Shape::Record(member) => value
            .as_object()
            .is_some_and(|object| object.values().all(|item| holds(item, member))),
        Shape::Strict(fields) => value
            .as_object()
            .is_some_and(|object| object_holds(object, fields)),
        Shape::TextWhere(accepts) => value.as_str().is_some_and(accepts),
    }
}
