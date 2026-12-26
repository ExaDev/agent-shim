//! Measures what headroom's transforms are worth on real conversations, offline: replays requests rebuilt from local Claude Code transcripts through scratch headroom daemons, one per settings variant, with a local fake upstream standing in for the provider.
//!
//! Usage: `agent-shim-dev headroom-measure [--transcript FILE]... [--projects-dir DIR]... [--sessions N] [--requests N] [--variant NAME]... [--out DIR [--resume]] [--dry-run]`
//!
//! Nothing leaves the machine: each daemon runs with `HEADROOM_OFFLINE=1` (headroom's no-egress switch), no telemetry and a throwaway workspace, and it forwards only to the loopback fake upstream, which answers every request with a canned reply. The replayed conversations are your own transcripts, so the per-request records written to `--out` carry token counts, transform names and timings but never message content, and sessions are named s1, s2, ... rather than by file.
//!
//! Settings come from the same `settings_args` and `settings_env` agent-shim uses to start its own daemon, so a variant is exactly what the corresponding `headroom` config block would run. The system prompt and tools are fixed placeholders of realistic size (the transcripts do not contain the real ones); they are the stable head of every request's prefix.

mod pure;
mod run;

pub use run::run;
