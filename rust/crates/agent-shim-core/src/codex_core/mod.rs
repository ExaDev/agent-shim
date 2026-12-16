//! Pure Codex translation, SSE stream/relay state machines, quota header synthesis,
//! auth file merge/validation, app-server schema parsers, and ambient guards.

pub mod anthropic;
pub mod auth;
pub mod events;
pub mod identity;
pub mod quota;
pub mod relay;
pub mod translate;

#[cfg(test)]
mod tests;
