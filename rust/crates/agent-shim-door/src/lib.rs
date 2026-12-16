//! Frontdoor daemon: supervisor, sticky listeners, `LiveSessionRegistry`, custody,
//! and `SIGUSR2` handover.

pub mod antigravity;
pub mod capability;
pub mod codex;
pub mod control_api;
pub mod custody;
pub mod door_client;
pub mod ensure;
pub mod events;
pub mod handover;
pub mod headroom_routing;
pub mod keepers;
pub mod lending;
pub mod lineage;
pub mod listeners;
pub mod logged_text;
pub mod passthrough;
pub mod pipeline;
pub mod provider_route;
pub mod rc_client_page;
pub mod registry;
pub mod replacement;
pub mod request_scan;
pub mod route;
pub mod splice;
pub mod state;
pub mod supervisor;
pub mod top_level_json;
pub mod usage_middleware;
pub mod watchdog;
