//! Painting text in the statusline's colours.

use crate::colour::{ColourSetting, Rgb, rgb_of_hex, rgb_of_setting};

/// The escape character that opens every control sequence.
const ESCAPE: char = '\u{1B}';

/// The reset that ends every painted run.
pub const RESET: &str = "\u{1B}[0m";

/// The SGR parameters of each colour name; `default` adds none.
const SGR_BY_NAME: [(&str, &str); 18] = [
    ("default", ""),
    ("dim", "2"),
    ("black", "30"),
    ("red", "31"),
    ("green", "32"),
    ("yellow", "33"),
    ("blue", "34"),
    ("magenta", "35"),
    ("cyan", "36"),
    ("white", "37"),
    ("brightBlack", "90"),
    ("brightRed", "91"),
    ("brightGreen", "92"),
    ("brightYellow", "93"),
    ("brightBlue", "94"),
    ("brightMagenta", "95"),
    ("brightCyan", "96"),
    ("brightWhite", "97"),
];

/// The SGR parameters of a 24-bit colour.
fn rgb_sgr(channels: Rgb) -> String {
    format!("38;2;{};{};{}", channels[0], channels[1], channels[2])
}

fn sgr_of(value: &ColourSetting) -> String {
    match value {
        ColourSetting::Index(index) => format!("38;5;{index}"),
        ColourSetting::Text(text) if text.starts_with('#') => rgb_sgr(rgb_of_hex(text)),
        ColourSetting::Text(name) => SGR_BY_NAME
            .iter()
            .find(|(known, _)| known == name)
            .map_or_else(String::new, |(_, sgr)| (*sgr).to_owned()),
    }
}

/// Whether the environment allows colour: `NO_COLOR` set, to anything, turns it off.
pub fn colour_enabled(no_color_is_set: bool) -> bool {
    !no_color_is_set
}

/// Paints text in the settings' colours. With colour off every role is plain, and a role set to `default` adds no escape either, so a palette of defaults leaves text byte for byte as it was.
pub struct Palette<'a> {
    /// The colour of each role, by role name.
    pub colours: &'a dyn Fn(&str) -> Option<ColourSetting>,
    pub enabled: bool,
}

impl Palette<'_> {
    /// The escape sequence that starts a role's colour, or an empty string when the role draws in the terminal's own colour or colour is off.
    pub fn ansi(&self, role: &str) -> String {
        let sgr = if self.enabled {
            (self.colours)(role)
                .map(|colour| sgr_of(&colour))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if sgr.is_empty() {
            String::new()
        } else {
            format!("{ESCAPE}[{sgr}m")
        }
    }

    /// `text` in the role's colour, ended with a reset; unchanged when the role adds no escape.
    pub fn paint(&self, role: &str, text: &str) -> String {
        let start = self.ansi(role);
        if start.is_empty() {
            text.to_owned()
        } else {
            format!("{start}{text}{RESET}")
        }
    }

    /// The escape sequence that starts a 24-bit colour of the statusline's own, or an empty string when colour is off.
    pub fn rgb(&self, channels: Rgb) -> String {
        if self.enabled {
            format!("{ESCAPE}[{}m", rgb_sgr(channels))
        } else {
            String::new()
        }
    }

    /// The RGB of a role's colour, which a gradient blends between.
    pub fn rgb_of(&self, role: &str) -> Option<Rgb> {
        (self.colours)(role).and_then(|colour| rgb_of_setting(&colour))
    }
}
