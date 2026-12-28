//! Drawing bars and writing figures: the colours a bar takes from its use, and the way tokens and durations are written.

use crate::colour::{Rgb, blend_rgb};
use crate::numbers::to_fixed;
use crate::palette::{Palette, RESET};

const SECONDS_PER_MINUTE: f64 = 60.0;
const MINUTES_PER_HOUR: f64 = 60.0;
const SECONDS_PER_DAY: f64 = 86_400.0;
const THOUSAND: f64 = 1_000.0;
const MILLION: f64 = 1_000_000.0;
const TEN: f64 = 10.0;
const FULL_PERCENT: f64 = 100.0;

/// `Math.round`: the nearest whole number, halves toward positive infinity.
fn round_half_up(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// The colour bands on a used fraction, as whole percentages: red from `critical_at`, yellow from `warn_at` and green under it.
#[derive(Clone, Copy, Debug)]
pub struct Bands {
    pub warn_at: f64,
    pub critical_at: f64,
}

/// How a bar's fill is coloured: `Off` draws the band's single colour, `Use` blends the bar's own, warning and critical colours by the use, and `Width` blends the bar's own colour into the critical one across the bar's cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gradient {
    Off,
    Use,
    Width,
}

/// The role a bar's own colour comes from: the context bar and the quota bars (and the memory bar) have their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OkRole {
    Context,
    Usage,
}

impl OkRole {
    fn name(self) -> &'static str {
        match self {
            Self::Context => "context",
            Self::Usage => "usage",
        }
    }

    fn warning(self) -> &'static str {
        match self {
            Self::Context => "warning",
            Self::Usage => "usageWarning",
        }
    }
}

/// How a bar and its figures are coloured.
pub struct BarStyle<'a> {
    pub bands: Bands,
    pub palette: &'a Palette<'a>,
    pub ok_role: OkRole,
    pub gradient: Gradient,
    /// The fraction the band is chosen by where it is not the fill's own: the context bar chooses its band by the percentage rounded to a whole number while its fill keeps the unrounded one.
    pub band_fraction: Option<f64>,
    pub filled: &'a str,
    pub empty: &'a str,
}

/// `text` in the escape sequence `color`, ended with a reset; unchanged when `color` is empty.
pub fn with_color(color: &str, text: &str) -> String {
    if color.is_empty() {
        text.to_owned()
    } else {
        format!("{color}{text}{RESET}")
    }
}

/// The escape sequence that colours a fraction of use by its band. For a measure that is better the higher it is (`is_used_metric` false) the bands are mirrored.
pub fn status_color(fraction: f64, is_used_metric: bool, style: &BarStyle<'_>) -> String {
    let yellow_at = style.bands.warn_at / FULL_PERCENT;
    let red_at = style.bands.critical_at / FULL_PERCENT;
    let ansi = |role: &str| style.palette.ansi(role);
    if is_used_metric {
        if fraction >= red_at {
            return ansi("critical");
        }
        return if fraction >= yellow_at {
            ansi(style.ok_role.warning())
        } else {
            ansi(style.ok_role.name())
        };
    }
    if fraction <= (FULL_PERCENT - style.bands.critical_at) / FULL_PERCENT {
        return ansi("critical");
    }
    if fraction <= (FULL_PERCENT - style.bands.warn_at) / FULL_PERCENT {
        ansi(style.ok_role.warning())
    } else {
        ansi(style.ok_role.name())
    }
}

/// A role's colour as a gradient stop: the role, whose own escape the stop draws, and the RGB the gradient blends from or to.
struct Stop {
    role: &'static str,
    rgb: Rgb,
}

fn stop_of(role: &'static str, style: &BarStyle<'_>) -> Option<Stop> {
    style.palette.rgb_of(role).map(|rgb| Stop { role, rgb })
}

/// The escape between two stops, `at` of the way from the first to the second: each stop's own role escape at its end and a 24-bit blend of their RGB strictly between.
fn colour_between(from: &Stop, to: &Stop, at: f64, style: &BarStyle<'_>) -> String {
    if at <= 0.0 {
        return style.palette.ansi(from.role);
    }
    if at >= 1.0 {
        return style.palette.ansi(to.role);
    }
    style.palette.rgb(blend_rgb(from.rgb, to.rgb, at))
}

/// The gradient's colour for a fill that follows its use, or `None` when a stop names no RGB of its own.
fn gradient_color_of(fraction: f64, style: &BarStyle<'_>) -> Option<String> {
    let ok = stop_of(style.ok_role.name(), style)?;
    let warning = stop_of(style.ok_role.warning(), style)?;
    let critical = stop_of("critical", style)?;
    let warn_at = style.bands.warn_at / FULL_PERCENT;
    let critical_at = style.bands.critical_at / FULL_PERCENT;
    Some(if fraction < warn_at {
        colour_between(&ok, &warning, fraction / warn_at, style)
    } else {
        colour_between(
            &warning,
            &critical,
            (fraction - warn_at) / (critical_at - warn_at),
            style,
        )
    })
}

/// Where a column of a fill sits across the bar's cells: 0 at the first cell, 1 at the last.
fn across_bar(column: usize, cells: usize) -> f64 {
    if cells <= 1 {
        0.0
    } else {
        column as f64 / (cells - 1) as f64
    }
}

fn fill_of(fraction: f64, filled: usize, cells: usize, style: &BarStyle<'_>) -> String {
    let width_stops = if style.gradient == Gradient::Width {
        stop_of(style.ok_role.name(), style).zip(stop_of("critical", style))
    } else {
        None
    };
    if let Some((ok, critical)) = width_stops.filter(|_| filled > 0) {
        return (0..filled)
            .map(|column| {
                format!(
                    "{}{}",
                    colour_between(&ok, &critical, across_bar(column, cells), style),
                    style.filled
                )
            })
            .collect();
    }
    let by_use = if style.gradient == Gradient::Use {
        gradient_color_of(fraction, style)
    } else {
        None
    };
    let color = by_use
        .unwrap_or_else(|| status_color(style.band_fraction.unwrap_or(fraction), true, style));
    format!("{color}{}", style.filled.repeat(filled))
}

/// A bar that fills with `fraction`, `cells` fill positions wide between its brackets.
pub fn draw_bar(fraction: f64, cells: usize, style: &BarStyle<'_>) -> String {
    let clamped = fraction.clamp(0.0, 1.0);
    let filled = round_half_up(clamped * cells as f64) as usize;
    let empty_color = style.palette.ansi("empty");
    let fill = fill_of(clamped, filled, cells, style);
    let empty = style.empty.repeat(cells - filled);
    // With no colour on the fill or the empty part, the bar is drawn plain, as colour off and a palette of defaults leave it: no escape and no reset.
    if fill == style.filled.repeat(filled) && empty_color.is_empty() {
        format!("[{fill}{empty}]")
    } else {
        format!("[{fill}{empty_color}{empty}{RESET}]")
    }
}

/// A token count as the statusline writes it: `950`, `1.5k`, `12k`, `2M`, `1.3M`.
pub fn format_tokens(count: f64) -> String {
    if count >= MILLION {
        let value = count / MILLION;
        return if value % 1.0 == 0.0 {
            format!("{}M", round_half_up(value))
        } else {
            format!("{}M", to_fixed(value, 1))
        };
    }
    if count >= THOUSAND {
        let value = count / THOUSAND;
        return if value >= TEN {
            format!("{}k", round_half_up(value))
        } else {
            format!("{}k", to_fixed(value, 1))
        };
    }
    format!("{}", round_half_up(count))
}

/// A time left as the statusline writes it: days and hours (`6d 17h`), hours and padded minutes (`4h 03m`), minutes (`23m`), seconds under a minute (`45s`), and the word for available for nothing outstanding.
pub fn format_duration(seconds: Option<f64>, available: &str) -> String {
    let Some(seconds) = seconds.filter(|seconds| *seconds > 0.0) else {
        return available.to_owned();
    };
    if seconds < SECONDS_PER_MINUTE {
        return format!("{seconds}s");
    }
    let days = (seconds / SECONDS_PER_DAY).floor();
    let hours = ((seconds % SECONDS_PER_DAY) / (MINUTES_PER_HOUR * SECONDS_PER_MINUTE)).floor();
    let minutes =
        ((seconds % (MINUTES_PER_HOUR * SECONDS_PER_MINUTE)) / SECONDS_PER_MINUTE).floor();
    if days > 0.0 {
        return format!("{days}d {hours}h");
    }
    if hours > 0.0 {
        return format!("{hours}h {minutes:02}m");
    }
    format!("{minutes}m")
}
