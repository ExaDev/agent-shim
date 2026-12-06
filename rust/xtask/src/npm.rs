//! `npm`: builds the files the package's own modules import from the wasm binding, with the generator every repository that ships a wasm package shares.

use std::path::{Path, PathBuf};

use wasm_npm::build::{Layout, build_npm_package};
use wasm_npm::{Companion, Kind, Package};

use crate::error::TaskError;

/// The package: the binding crate, the stem of the glue `wasm-bindgen` writes, and the directory of the repository the generated files go to. Its own modules import the files, so they are a companion and not the entry point.
const PACKAGE: Package<'static> = Package {
    name: "agent-shim",
    binding: "agent-shim-wasm",
    glue: "agent_shim_wasm",
    out_dir: "wasm",
    kind: Kind::Companion,
    errors_js: "",
    errors_declarations: "",
    measure_cfg: None,
};

/// Writes nothing of its own: this package's modules import the glue, and the generator's `#init` modules are everything it needs beside it.
struct NoExtraFiles;

impl Companion for NoExtraFiles {
    fn write(&self, _package: &Package<'_>, _dist: &Path) -> Result<(), String> {
        Ok(())
    }
}

/// The repository's `rust` directory, which this crate sits in.
fn rust_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// Builds the package, naming the step that failed when one does.
pub fn run() -> Result<Vec<String>, TaskError> {
    let rust = rust_directory();
    let root = rust.parent().ok_or_else(|| {
        TaskError::Build("the rust directory has no parent to hold the package".to_owned())
    })?;
    let layout = Layout {
        rust: &rust,
        package_directory: root,
        install_command: "sh scripts/rust.sh install-wasm-bindgen",
    };
    build_npm_package(&PACKAGE, None, &layout, Some(&NoExtraFiles)).map_err(TaskError::Build)?;
    Ok(Vec::new())
}
