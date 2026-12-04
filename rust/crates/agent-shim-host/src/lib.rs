//! What the host machine knows that pure code cannot: the time zone database and the locale's own time and date patterns.

mod real_machine;
mod real_ports;
mod wall_clock;

pub use wall_clock::{ClockError, HourCycle, WallClock, format_wall_clock, local_day};

pub use real_machine::{RealSocketTrust, UnixHeadroomGet, locale_of, memory_use, time_zone_of};
pub use real_ports::RealPorts;
