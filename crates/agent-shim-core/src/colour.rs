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

/// The side of the 6x6x6 colour cube the 256-colour palette holds.
const CUBE_SIDE: u32 = 6;
/// The palette's first cube index; the named colours come before it.
const CUBE_FIRST_INDEX: u32 = 16;
/// The greyscale ramp's first index: the cube's colours come before it.
const GREYSCALE_FIRST_INDEX: u32 = CUBE_FIRST_INDEX + CUBE_SIDE * CUBE_SIDE * CUBE_SIDE;
/// The greyscale ramp's first shade and the step between its shades.
const GREYSCALE_START: u32 = 8;
const GREYSCALE_STEP: u32 = 10;
/// The cube's channel ramp: level 0 is none of the channel and every level above adds 40 from 55.
const CUBE_CHANNEL_BASE: u32 = 55;
const CUBE_CHANNEL_STEP: u32 = 40;

/// A channel fully on, and the other channel values of xterm's own default scheme.
const FULL: u8 = 255;
const NORMAL_PRIMARY: u8 = 205;
const SCHEME_WHITE: u8 = 229;
const SCHEME_BLUE: u8 = 238;
const BRIGHT_BLACK_GREY: u8 = 127;
const BRIGHT_BLUE_TINT: u8 = 92;

/// The colour names that name a colour of their own, in the order of the palette's first sixteen indexes, each with the RGB xterm's default scheme gives it.
const NAMED_RGB: [(&str, Rgb); 16] = [
    ("black", [0, 0, 0]),
    ("red", [NORMAL_PRIMARY, 0, 0]),
    ("green", [0, NORMAL_PRIMARY, 0]),
    ("yellow", [NORMAL_PRIMARY, NORMAL_PRIMARY, 0]),
    ("blue", [0, 0, SCHEME_BLUE]),
    ("magenta", [NORMAL_PRIMARY, 0, NORMAL_PRIMARY]),
    ("cyan", [0, NORMAL_PRIMARY, NORMAL_PRIMARY]),
    ("white", [SCHEME_WHITE, SCHEME_WHITE, SCHEME_WHITE]),
    (
        "brightBlack",
        [BRIGHT_BLACK_GREY, BRIGHT_BLACK_GREY, BRIGHT_BLACK_GREY],
    ),
    ("brightRed", [FULL, 0, 0]),
    ("brightGreen", [0, FULL, 0]),
    ("brightYellow", [FULL, FULL, 0]),
    ("brightBlue", [BRIGHT_BLUE_TINT, BRIGHT_BLUE_TINT, FULL]),
    ("brightMagenta", [FULL, 0, FULL]),
    ("brightCyan", [0, FULL, FULL]),
    ("brightWhite", [FULL, FULL, FULL]),
];

/// A colour as a `colours` setting writes it: an index into the 256-colour palette, or a name or `#rrggbb` text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColourSetting {
    Index(u32),
    Text(String),
}

fn cube_channel(level: u32) -> u8 {
    if level == 0 {
        0
    } else {
        u8::try_from(CUBE_CHANNEL_BASE + CUBE_CHANNEL_STEP * level).unwrap_or(FULL)
    }
}

/// The RGB of an index into the 256-colour palette as the xterm scheme defines it: a named colour below 16, a cube colour at 16 to 231 and a greyscale one from 232.
fn palette_index_rgb(index: u32) -> Option<Rgb> {
    if index < CUBE_FIRST_INDEX {
        return NAMED_RGB
            .get(usize::try_from(index).ok()?)
            .map(|(_, rgb)| *rgb);
    }
    if index < GREYSCALE_FIRST_INDEX {
        let cube = index - CUBE_FIRST_INDEX;
        return Some([
            cube_channel(cube / (CUBE_SIDE * CUBE_SIDE)),
            cube_channel(cube / CUBE_SIDE % CUBE_SIDE),
            cube_channel(cube % CUBE_SIDE),
        ]);
    }
    let grey = u8::try_from(GREYSCALE_START + GREYSCALE_STEP * (index - GREYSCALE_FIRST_INDEX))
        .unwrap_or(FULL);
    Some([grey, grey, grey])
}

/// The RGB of a colour setting: `#rrggbb` as it stands, a palette index as the xterm scheme defines it, and a name at the default that scheme gives it. `None` for `default` and `dim`, which name no colour of their own.
pub fn rgb_of_setting(value: &ColourSetting) -> Option<Rgb> {
    match value {
        ColourSetting::Index(index) => palette_index_rgb(*index),
        ColourSetting::Text(text) if text.starts_with('#') => Some(rgb_of_hex(text)),
        ColourSetting::Text(name) => NAMED_RGB
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, rgb)| *rgb),
    }
}
