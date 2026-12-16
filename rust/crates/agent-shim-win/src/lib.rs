//! Safe wrappers around the Windows APIs the standard library lacks.
//!
//! Every direct Win32 FFI call in this repository is confined to this crate,
//! isolated behind safe Rust APIs with single-operation documented `unsafe`
//! blocks.

pub mod console;
pub mod fs;
pub mod net;
pub mod process;
