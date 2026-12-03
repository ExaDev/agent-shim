//! Colours as three channels.

/// A colour as red, green and blue.
pub type Rgb = [u8; 3];

const CHANNEL_DIGITS: usize = 2;
const HEX_RADIX: u32 = 16;
const HASH_LENGTH: usize = 1;

/// A `#rrggbb` value as its three channels.
pub fn rgb_of_hex(value: &str) -> Rgb {
    let channel = |index: usize| {
        let start = HASH_LENGTH + index * CHANNEL_DIGITS;
        value
            .get(start..start + CHANNEL_DIGITS)
            .and_then(|digits| u32::from_str_radix(digits, HEX_RADIX).ok())
            .and_then(|number| u8::try_from(number).ok())
            .unwrap_or(0)
    };
    [channel(0), channel(1), channel(2)]
}

/// `Math.round`: the nearest whole number, halves toward positive infinity.
fn round_half_up(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `from` at 0 and `to` at 1, each channel interpolated on its own, linearly, and rounded to the nearest whole value (halves upward).
pub fn blend_rgb(from: Rgb, to: Rgb, at: f64) -> Rgb {
    let channel = |start: u8, end: u8| {
        let start = f64::from(start);
        round_half_up(start + (f64::from(end) - start) * at).clamp(0.0, 255.0) as u8
    };
    [
        channel(from[0], to[0]),
        channel(from[1], to[1]),
        channel(from[2], to[2]),
    ]
}
