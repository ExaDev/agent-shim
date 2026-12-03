//! The pure parts of agent-shim, free of the operating system: they take text and return text, so they run unchanged natively and in the wasm build.

pub mod ansi;
pub mod graphemes;
pub mod truncate;
/// Generated data, kept as `scripts/width-tables.mjs` writes it.
#[rustfmt::skip]
pub mod unicode_tables;
pub mod width;
