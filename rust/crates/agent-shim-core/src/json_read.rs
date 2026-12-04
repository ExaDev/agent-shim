//! Reading the JSON the statusline keeps between refreshes as the schemas that wrote it read it: every object has exactly the keys its schema names, a key it marks optional may be absent, and anything else is refused, so a file another release wrote or a write cut short is read as absent and never as a state.

use serde_json::{Map, Value};

/// The largest whole number JavaScript holds exactly, which the schemas' whole numbers may not pass.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// The members of `value` when it is an object whose keys are all among `keys`.
pub(crate) fn strict<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Map<String, Value>> {
    let map = value.as_object()?;
    map.keys()
        .all(|key| keys.contains(&key.as_str()))
        .then_some(map)
}

/// An optional member: `Some(None)` when it is absent, `Some(Some(_))` when it reads as `read` says, and `None` when it is present and does not.
pub(crate) fn optional<T>(
    map: &Map<String, Value>,
    key: &str,
    read: impl Fn(&Value) -> Option<T>,
) -> Option<Option<T>> {
    match map.get(key) {
        None => Some(None),
        Some(value) => read(value).map(Some),
    }
}

/// A required member.
pub(crate) fn required<T>(
    map: &Map<String, Value>,
    key: &str,
    read: impl Fn(&Value) -> Option<T>,
) -> Option<T> {
    read(map.get(key)?)
}

pub(crate) fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}

pub(crate) fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

pub(crate) fn boolean(value: &Value) -> Option<bool> {
    value.as_bool()
}

/// A whole number from zero, as `z.number().int().nonnegative()` reads one.
pub(crate) fn count(value: &Value) -> Option<f64> {
    let number = value.as_f64()?;
    (number >= 0.0 && number.fract() == 0.0 && number <= MAX_SAFE_INTEGER).then_some(number)
}

/// A whole number from zero of any size, as a count refined with `Number.isInteger` reads one.
pub(crate) fn whole_count(value: &Value) -> Option<f64> {
    let number = value.as_f64()?;
    (number >= 0.0 && number.fract() == 0.0).then_some(number)
}

/// The literal `true`.
pub(crate) fn literal_true(value: &Value) -> Option<()> {
    (value.as_bool() == Some(true)).then_some(())
}

/// A member that is `true` or absent.
pub(crate) fn flag(map: &Map<String, Value>, key: &str) -> Option<bool> {
    optional(map, key, literal_true).map(|flag| flag.is_some())
}

/// An array whose every element reads as `read` says.
pub(crate) fn array<T>(value: &Value, read: impl Fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    value.as_array()?.iter().map(read).collect()
}
