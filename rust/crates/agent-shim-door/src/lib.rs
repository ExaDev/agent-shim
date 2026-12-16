//! Frontdoor daemon: supervisor, sticky listeners, `LiveSessionRegistry`, custody,
//! and `SIGUSR2` handover.

pub mod custody;
pub mod ensure;
pub mod handover;
pub mod listeners;
pub mod registry;
pub mod replacement;
pub mod state;
pub mod supervisor;
pub mod watchdog;
