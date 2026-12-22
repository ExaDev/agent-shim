//! Scheduled jobs store (`config.json` `jobs` section).

use serde_json::{Map, Value};

use crate::config_schema::TimeZoneCheck;
use crate::config_store::{ConfigFs, ConfigStoreError};
use crate::names::is_file_name;
use crate::paths::LayoutPaths;

use super::{patch_global_config, read_global_config};

/// Named scheduled job entry returned by [`list_jobs`].
#[derive(Clone, Debug, PartialEq)]
pub struct JobEntry {
    pub name: String,
    pub job: Value,
}

/// Validates a job name against the file-naming rule (`is_file_name`).
///
/// # Errors
///
/// Returns `ConfigStoreError::UnsafeName` when invalid.
pub fn require_new_job_name(name: &str) -> Result<(), ConfigStoreError> {
    if !is_file_name(name) {
        return Err(ConfigStoreError::UnsafeName {
            name: name.to_owned(),
            kind: "job",
            message: format!(
                "\"{name}\" is not a valid job name: it must start with a letter or number and may then contain letters, numbers, dots, hyphens and underscores."
            ),
        });
    }
    Ok(())
}

/// Reads all configured jobs from `config.json`.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn read_jobs(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Map<String, Value>, ConfigStoreError> {
    Ok(read_global_config(fs, paths, is_time_zone)?
        .and_then(|outcome| {
            outcome
                .value
                .get("jobs")
                .and_then(Value::as_object)
                .cloned()
        })
        .unwrap_or_default())
}

/// Writes the full `jobs` map back to `config.json`, removing `jobs` when empty.
///
/// # Errors
///
/// Returns `Validation`, `NotJson`, or `Io`.
pub fn write_jobs(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    jobs: &Map<String, Value>,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let val = (!jobs.is_empty()).then(|| Value::Object(jobs.clone()));
    patch_global_config(
        fs,
        paths,
        &[("jobs", val.as_ref())],
        is_time_zone,
        pid,
        token,
    )?;
    Ok(())
}

/// Lists all jobs sorted alphabetically by name (matching JS `localeCompare` over ASCII/UTF-8 names).
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn list_jobs(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Vec<JobEntry>, ConfigStoreError> {
    let mut entries: Vec<JobEntry> = read_jobs(fs, paths, is_time_zone)?
        .into_iter()
        .map(|(name, job)| JobEntry { name, job })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// Reads one job or returns `Ok(None)` when absent.
///
/// # Errors
///
/// Returns `NotJson`, `Validation`, or `Io`.
pub fn get_job(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Option<Value>, ConfigStoreError> {
    Ok(read_jobs(fs, paths, is_time_zone)?.get(name).cloned())
}

/// Reads one job or fails with `NotFound`.
///
/// # Errors
///
/// Returns `NotFound`, `NotJson`, `Validation`, or `Io`.
pub fn require_job(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    is_time_zone: TimeZoneCheck<'_>,
) -> Result<Value, ConfigStoreError> {
    get_job(fs, paths, name, is_time_zone)?.ok_or_else(|| ConfigStoreError::NotFound {
        kind: "job",
        name: name.to_owned(),
        detail: format!("No job named \"{name}\". Run `agent-shim job add {name} ...` first."),
    })
}

/// Defines a new job in `config.json`.
///
/// # Errors
///
/// Returns `UnsafeName`, `AlreadyExists`, `Validation`, `NotJson`, or `Io`.
pub fn add_job(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    job: &Value,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<Value, ConfigStoreError> {
    require_new_job_name(name)?;
    let mut jobs = read_jobs(fs, paths, is_time_zone)?;
    if jobs.contains_key(name) {
        return Err(ConfigStoreError::AlreadyExists {
            kind: "job",
            name: name.to_owned(),
            detail: format!(
                "A job named \"{name}\" already exists. Remove it with `agent-shim job remove {name}` to define it again."
            ),
        });
    }
    jobs.insert(name.to_owned(), job.clone());
    let patched = patch_global_config(
        fs,
        paths,
        &[("jobs", Some(&Value::Object(jobs)))],
        is_time_zone,
        pid,
        token,
    )?;
    Ok(patched
        .get("jobs")
        .and_then(|j| j.get(name))
        .cloned()
        .unwrap_or_else(|| job.clone()))
}

/// Removes an existing job from `config.json`.
///
/// # Errors
///
/// Returns `NotFound`, `Validation`, `NotJson`, or `Io`.
pub fn remove_job(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    is_time_zone: TimeZoneCheck<'_>,
    pid: u32,
    token: &str,
) -> Result<(), ConfigStoreError> {
    let mut jobs = read_jobs(fs, paths, is_time_zone)?;
    if jobs.shift_remove(name).is_none() {
        return Err(ConfigStoreError::NotFound {
            kind: "job",
            name: name.to_owned(),
            detail: format!("No job named \"{name}\". Run `agent-shim job add {name} ...` first."),
        });
    }
    write_jobs(fs, paths, &jobs, is_time_zone, pid, token)
}

/// Rewrites every job targeting identity `from` to target `to`, returning the new jobs map and the changed job names.
#[must_use]
pub fn rename_identity_in_jobs(
    jobs: &Map<String, Value>,
    from: &str,
    to: &str,
) -> Option<(Map<String, Value>, Vec<String>)> {
    let mut renamed = Vec::new();
    let mut next = Map::with_capacity(jobs.len());
    for (name, job) in jobs {
        let target_identity = job
            .get("target")
            .and_then(|t| t.get("identity"))
            .and_then(Value::as_str);
        if target_identity == Some(from) {
            let mut updated_job = job.as_object().cloned().unwrap_or_default();
            let mut updated_target = updated_job
                .get("target")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            updated_target.insert("identity".to_owned(), Value::String(to.to_owned()));
            updated_job.insert("target".to_owned(), Value::Object(updated_target));
            next.insert(name.clone(), Value::Object(updated_job));
            renamed.push(name.clone());
        } else {
            next.insert(name.clone(), job.clone());
        }
    }
    if renamed.is_empty() {
        None
    } else {
        renamed.sort();
        Some((next, renamed))
    }
}
