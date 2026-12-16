//! Interactive TTY pool supervision, in-process session control plugin,
//! hook-state coordination, quota-refusal session migration, and live/post-move
//! `/compact` orchestration matching `src/supervise/*.ts`.

pub mod compaction;
pub mod control;
pub mod hook_guard;
pub mod launch;
pub mod marks;
pub mod mover;
pub mod ports;
pub mod registry;
pub mod supervisor;
pub mod transcript;

/// Maximum duration (`/compact` on a full conversation) before compaction is abandoned (`900_000 ms`, `src/supervise/compactTimeout.ts`).
pub const COMPACT_TIMEOUT_MS: u64 = 900_000;
