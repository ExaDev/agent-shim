//! Number formatting that agrees with JavaScript's, which differs from Rust's on exact ties.

use serde_json::Value;

/// `integer` written with a decimal point `digits` places from the right.
fn place_decimal_point(integer: u128, digits: usize) -> String {
    let mut text = integer.to_string();
    while text.len() <= digits {
        text.insert(0, '0');
    }
    let (whole, fraction) = text.split_at(text.len() - digits);
    if digits == 0 {
        whole.to_owned()
    } else {
        format!("{whole}.{fraction}")
    }
}

/// The doubles' mantissa is 53 bits wide, and a mantissa is scaled by powers of two only up to this exponent before the value is certainly not a tie.
const MANTISSA_BITS: u32 = 52;
const EXPONENT_BIAS: i32 = 1075;
const MAX_TIE_SHIFT: i32 = 100;

/// When `value` (not negative) lies exactly half way between two numbers of `digits` decimals, the smaller of the two as a count of units of the last decimal. A double is a whole number of halves of such a unit only when its exact binary value says so, which multiplying in floating point cannot tell.
fn exact_tie_floor(value: f64, digits: usize) -> Option<u128> {
    let bits = value.to_bits();
    let exponent_field = i32::try_from((bits >> MANTISSA_BITS) & 0x7FF).ok()?;
    if exponent_field == 0 || exponent_field == 0x7FF {
        return None;
    }
    let mantissa = u128::from((bits & ((1u64 << MANTISSA_BITS) - 1)) | (1u64 << MANTISSA_BITS));
    let exponent = exponent_field - EXPONENT_BIAS;
    let ten_power = 10u128.checked_pow(u32::try_from(digits).ok()?)?;
    // value = mantissa * 2^exponent; twice the value in units of the last decimal is mantissa * 2^(exponent + 1) * 10^digits.
    let doubled = mantissa.checked_mul(ten_power)?;
    let shift = exponent + 1;
    let units = if shift >= 0 {
        doubled.checked_mul(1u128.checked_shl(u32::try_from(shift).ok()?)?)?
    } else {
        let divisor_bits = u32::try_from(-shift)
            .ok()
            .filter(|_| -shift <= MAX_TIE_SHIFT)?;
        let divisor = 1u128.checked_shl(divisor_bits)?;
        if doubled % divisor != 0 {
            return None;
        }
        doubled / divisor
    };
    (units % 2 == 1).then_some(units / 2)
}

/// `value` written with `digits` decimals as `Number.prototype.toFixed` writes it: the nearest value, and where two are equally near the larger magnitude. Rust's own formatting rounds an exact tie to the even digit, so `0.25` is `0.2` there and `0.3` here.
pub fn to_fixed(value: f64, digits: usize) -> String {
    if value < 0.0 {
        return format!("-{}", to_fixed(-value, digits));
    }
    let value = if value == 0.0 { 0.0 } else { value };
    match exact_tie_floor(value, digits) {
        Some(floor) => place_decimal_point(floor + 1, digits),
        None => format!("{value:.digits$}"),
    }
}

/// The decimals a written percentage is rounded to.
const WRITTEN_PERCENT_DECIMALS: usize = 1;

/// A percentage as the rows write it: rounded to one decimal, and written without the decimal when that leaves a whole number (`37`, `4`, but `37.4`).
pub fn written_percent(percent: f64) -> String {
    let rounded: f64 = to_fixed(percent, WRITTEN_PERCENT_DECIMALS)
        .parse()
        .unwrap_or(percent);
    if rounded != rounded.trunc() {
        return to_fixed(rounded, WRITTEN_PERCENT_DECIMALS);
    }
    // `String(-0)` is `0`.
    let whole = format!("{rounded:.0}");
    if whole == "-0" { "0".to_owned() } else { whole }
}

/// JavaScript's `Number(text)`: white space trimmed, an empty text zero, the `0x`, `0o` and `0b` forms of whole numbers, `Infinity` and decimal numbers with an optional sign, fraction and exponent; `None` for anything else (JavaScript's `NaN`).
pub fn js_number(text: &str) -> Option<f64> {
    let trimmed = text.trim_matches(crate::sanitise::is_js_space);
    if trimmed.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = trimmed.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|ch| ch.is_digit(radix)) {
                return None;
            }
            return Some(digits.chars().fold(0.0, |acc, ch| {
                acc * f64::from(radix) + f64::from(ch.to_digit(radix).unwrap_or(0))
            }));
        }
    }
    let (sign, unsigned) = match trimmed.as_bytes()[0] {
        b'+' => (1.0, &trimmed[1..]),
        b'-' => (-1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    if unsigned == "Infinity" {
        return Some(sign * f64::INFINITY);
    }
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(at) => (&unsigned[..at], Some(&unsigned[at + 1..])),
        None => (unsigned, None),
    };
    let (whole, fraction) = mantissa
        .split_once('.')
        .map_or((mantissa, None), |(whole, fraction)| {
            (whole, Some(fraction))
        });
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    let mantissa_ok = digits(whole)
        && fraction.is_none_or(digits)
        && (!whole.is_empty() || fraction.is_some_and(|fraction| !fraction.is_empty()));
    let exponent_ok = exponent.is_none_or(|exponent| {
        let unsigned_exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        !unsigned_exponent.is_empty() && digits(unsigned_exponent)
    });
    if !mantissa_ok || !exponent_ok {
        return None;
    }
    unsigned.parse::<f64>().ok().map(|value| sign * value)
}

/// `value` as the JSON number JavaScript writes for it: a whole one without a fraction, so that it reads back as an integer, and `null` for one that is not finite.
#[must_use]
pub fn json_number(value: f64) -> Value {
    serde_json::from_str(&js_number_string(value)).unwrap_or(Value::Null)
}

/// JavaScript's `String(number)`: the shortest digits that read back as the same double, written as plain digits for exponents from -7 up to 20 and as `d.ddde+x` beyond, with `NaN` and the infinities as words and either zero as `0`.
pub fn js_number_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-Infinity" } else { "Infinity" }.to_owned();
    }
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let point: i32 = exponent.parse::<i32>().unwrap_or(0) + 1;
    let count = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let body = if count <= point && point <= 21 {
        format!(
            "{digits}{}",
            "0".repeat(usize::try_from(point - count).unwrap_or(0))
        )
    } else if 0 < point && point <= 21 {
        let (whole, fraction) = digits.split_at(usize::try_from(point).unwrap_or(0));
        format!("{whole}.{fraction}")
    } else if -6 < point && point <= 0 {
        format!(
            "0.{}{digits}",
            "0".repeat(usize::try_from(-point).unwrap_or(0))
        )
    } else {
        let sign = if point - 1 < 0 { '-' } else { '+' };
        let exponent_text = format!("{sign}{}", (point - 1).abs());
        match digits.split_at(1) {
            (first, "") => format!("{first}e{exponent_text}"),
            (first, rest) => format!("{first}.{rest}e{exponent_text}"),
        }
    };
    if value < 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

#[cfg(test)]
mod js_number_string_tests {
    use super::js_number_string;

    #[test]
    fn writes_numbers_as_javascript_does() {
        for (value, text) in [
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (-12.5, "-12.5"),
            (100.0, "100"),
            (0.1, "0.1"),
            (1e21, "1e+21"),
            (1.5e300, "1.5e+300"),
            (1e-7, "1e-7"),
            (0.000001, "0.000001"),
            (123456789012345680000.0, "123456789012345680000"),
            (f64::NAN, "NaN"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(js_number_string(value), text);
        }
    }
}
