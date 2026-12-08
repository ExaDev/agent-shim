//! Resolving which of a configuration's sharing rules decide each entry of `~/.claude`, and what the farm of links built from them holds.

pub mod conditions;
pub mod decide;
pub mod extends;
pub mod flatten;
pub mod json;
pub mod matching;
pub mod pipeline;
pub mod plan;
pub mod projects;
pub mod reconcile;
pub mod types;
pub mod walk;
pub mod walk_policy;
