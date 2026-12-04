//! The pure parts of agent-shim, free of the operating system: they take text and return text, so they run unchanged natively and in the wasm build.

pub mod activity;
pub mod ansi;
pub mod bar_grid;
pub mod cache_file;
pub mod colour;
pub mod config_counts;
pub mod context_frame;
pub mod cost;
pub mod daily_ledger;
pub mod elements;
pub mod enrich;
pub mod graphemes;
pub mod iso_time;
pub(crate) mod json_read;
pub mod keys;
pub mod layout;
pub mod memory;
pub mod messages;
pub mod model_id;
pub mod numbers;
pub mod palette;
pub mod path_join;
pub mod path_norm;
pub mod payload;
pub mod platform;
pub mod ports;
pub mod project_path;
pub mod reader;
pub mod record;
pub mod render;
pub mod resolve;
pub mod sanitise;
pub mod session;
pub mod session_format;
pub mod sha256;
pub mod speed;
pub mod statusline_settings;
pub mod style;
pub mod tokens;
pub mod transcript_identity;
pub mod truncate;
/// Generated data, kept as `scripts/width-tables.mjs` writes it.
#[rustfmt::skip]
pub mod unicode_tables;
pub mod vcs;
pub mod width;
