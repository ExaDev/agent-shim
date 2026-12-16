//! `schema`: writes the files the configuration is published as, `schema/<Name>.schema.json`, from the types that read the configuration, or checks that the files held in the repository are what the types write.

use std::fs;
use std::path::{Path, PathBuf};

use agent_shim_core::config_schemas::{SCHEMAS, published_text_for_tag};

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
    /// Rewrite `$id` to the GitHub Release download URL for `tag` in all published schemas.
    Stamp {
        /// Release tag (e.g. `v19.0.0`).
        tag: String,
        /// Optional output directory; defaults to `schema/`.
        out: Option<PathBuf>,
    },
    /// Report each file in the repository's `schema` directory that is not what the types write.
    Check,
}

/// Runs the task, returning the files that are stale or missing under [`Mode::Check`], and nothing otherwise.
pub fn run(mode: &Mode) -> Result<Vec<String>, TaskError> {
    let (directory, check, tag) = match mode {
        Mode::Write => (published_directory(), false, None),
        Mode::WriteTo(directory) => (directory.clone(), false, None),
        Mode::Stamp { tag, out } => {
            if tag.is_empty() {
                return Err(TaskError::Build(
                    "release tag for --stamp must be non-empty".to_owned(),
                ));
            }
            (
                out.clone().unwrap_or_else(published_directory),
                false,
                Some(tag.as_str()),
            )
        }
        Mode::Check => (published_directory(), true, None),
    };
    let mut stale = Vec::new();
    for schema in SCHEMAS {
        let text = published_text_for_tag(schema.name, tag)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_release_asset_ids_into_output_directory() {
        let out =
            std::env::temp_dir().join(format!("agent-shim-schema-stamp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&out);
        let problems = run(&Mode::Stamp {
            tag: "v19.0.0".to_owned(),
            out: Some(out.clone()),
        })
        .expect("stamp succeeds");
        assert!(problems.is_empty());
        assert_eq!(SCHEMAS.len(), 22);
        for schema in SCHEMAS {
            let content = fs::read_to_string(out.join(format!("{}.schema.json", schema.name)))
                .expect("read stamped schema");
            let expected_id = format!(
                "\"$id\": \"https://github.com/ExaDev/agent-shim/releases/download/v19.0.0/{}.schema.json\"",
                schema.name
            );
            assert!(
                content.contains(&expected_id),
                "{}: missing stamped $id",
                schema.name
            );
        }
        let _ = fs::remove_dir_all(&out);
    }
}
