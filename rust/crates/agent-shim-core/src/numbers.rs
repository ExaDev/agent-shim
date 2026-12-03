//! Number formatting that agrees with JavaScript's, which differs from Rust's on exact ties.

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
