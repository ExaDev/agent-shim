//! The door's request path end to end: naming, routing, rewriting and refusing, over the provider files and the ports a door reads.

#[cfg(unix)]
mod headroom_hop;
mod kept;
mod local_state;
mod override_targets;
mod passthrough;
mod pipeline;
mod provider_by_name;
mod world;
