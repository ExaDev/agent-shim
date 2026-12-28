//! Pure readers and live-state mergers for Claude Code session transcripts,
//! subagent hierarchies, task lists, and workflow runs.
//!
//! Operating-system free via the [`read::AgentFs`] trait so every function runs
//! identically in native CLI commands, daemon procedures, and in-memory tests.

pub mod live_tasks;
pub mod read;
pub mod sessions;

#[cfg(test)]
mod tests;
