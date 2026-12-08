//! What the host machine knows that pure code cannot: the time zone database and the locale's own time and date patterns.

#[cfg(unix)]
mod real_machine;
#[cfg(unix)]
mod real_ports;
mod wall_clock;
mod web_url;

pub use wall_clock::{
    ClockError, HourCycle, WallClock, format_wall_clock, is_time_zone, local_day,
};
pub use web_url::parse_url;

#[cfg(unix)]
pub use real_machine::{
    RealSocketTrust, UnixHeadroomGet, ignores_case, locale_of, memory_use, same_directory,
    time_zone_of,
};
#[cfg(unix)]
pub use real_ports::RealPorts;
