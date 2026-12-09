//! `schema`: writes the files the configuration is published as, `schema/<Name>.schema.json`, from the types that read the configuration, or checks that the files held in the repository are what the types write.

use std::fs;
use std::path::{Path, PathBuf};

use agent_shim_core::config_schemas::{SCHEMAS, published_text};

use crate::error::TaskError;

/// The repository's `schema` directory, which the published files are held in.
fn published_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("schema")
}

/// What the task is to do with the files.
pub enum Mode {
    /// Write the files into the repository's `schema` directory.
    Write,
    /// Write the files into the directory named, which is how the files are held against those in the repository.
    WriteTo(PathBuf),
    /// Report each file in the repository's `schema` directory that is not what the types write.
    Check,
}

/// Runs the task, returning the files that are stale or missing under [`Mode::Check`], and nothing otherwise.
pub fn run(mode: &Mode) -> Result<Vec<String>, TaskError> {
    let (directory, check) = match mode {
        Mode::Write => (published_directory(), false),
        Mode::WriteTo(directory) => (directory.clone(), false),
        Mode::Check => (published_directory(), true),
    };
    let mut stale = Vec::new();
    for schema in SCHEMAS {
        let text = published_text(schema.name)
            .ok_or_else(|| TaskError::Build(format!("no schema is written for {}", schema.name)))?;
        let path = directory.join(format!("{}.schema.json", schema.name));
        if check {
            match fs::read_to_string(&path) {
                Ok(held) if held == text => {}
                Ok(_) => stale.push(format!(
                    "{} is not what the types write: run `sh scripts/rust.sh xtask schema`",
                    path.display()
                )),
                Err(_) => stale.push(format!("{} is missing", path.display())),
            }
        } else {
            fs::create_dir_all(&directory).map_err(|source| TaskError::Io {
                path: directory.clone(),
                source,
            })?;
            fs::write(&path, text).map_err(|source| TaskError::Io { path, source })?;
        }
    }
    Ok(stale)
}
