//! Resolving which of a configuration's sharing rules decide each entry of `~/.claude`, and what the farm of links built from them holds.

pub mod conditions;
pub mod extends;
pub mod flatten;
pub mod matching;
pub mod projects;
pub mod types;
pub mod walk;
