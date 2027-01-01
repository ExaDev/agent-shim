//! The door's request path end to end: naming, routing, rewriting and refusing, over the provider files and the ports a door reads.

mod buffered;
#[cfg(unix)]
mod headroom_hop;
mod kept;
mod local_state;
mod override_targets;
mod overrides_over_time;
mod own_login;
mod passthrough;
mod paths_by_session;
mod pipeline;
mod provider_by_name;
mod selector_state;
mod world;
