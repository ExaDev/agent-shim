//! CLI handler for `agent-shim doctor`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_shim_core::check_report::{CommandRunPort, ListenerVerdict, credentials_file_path};
use agent_shim_core::claude_shim::{
    ClaudeShimState, PathShadowStatus, command_filename, find_path_shadow, refine_path_shadow,
};
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::credentials::CredentialPort as _;
use agent_shim_core::doctor::{
    AllowlistFileProblem, DanglingFarmLink, DisplacedIdentityRecord, DoctorBinaryDiscovery,
    DoctorClaudeShimInput, DoctorConfigProfileInput, DoctorFarmLinksInput, DoctorFileInput,
    DoctorFrontDoorInput, DoctorHeadroomAllowlist, DoctorHeadroomInput, DoctorIdentityInput,
    DoctorIdentityRecordsInput, DoctorPathResolution, DoctorProviderInput, DoctorReport,
    EarlierReleaseDaemon, FrontDoorListenerReading, FrontDoorSessionSummary,
    FrontDoorSupervisorListing, RcSelfHostMintFacts, RunDoctorParams, UndeterminedFrontDoor,
    diagnose_allowlist_drift, doctor_report_to_json, format_doctor_report, run_doctor,
    unreadable_message,
};
use agent_shim_core::identity_records::IDENTITY_FILE;
use agent_shim_core::identity_rename::journal::{
    describe_interrupted_name_rename, list_rename_journals, stray_name_rename_record_files,
    unfinished_name_renames,
};
use agent_shim_core::launcher_core::catalogue::{
    STEP_TIMEOUT_MISE_LOOKUP_MS, STEP_TIMEOUT_PROCESS_TABLE_MS, catalogue_settings_path,
    parse_catalogue_settings,
};
use agent_shim_core::launcher_core::farm::dangling_farm_links;
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::selectors::SelectorPorts;
use agent_shim_core::stores::identities::{
    identity_id_exists, identity_records, list_identity_directories,
};
use agent_shim_core::stores::read_global_config;
use agent_shim_core::usage::store::{read_account_metadata_strict, read_usage_snapshot};
use agent_shim_core::usage::windows::UsageSnapshot;
use agent_shim_core::version_discovery::{VersionsDirEntry, installed_versions};
use agent_shim_door::headroom_routing::{
    RealHeadroomSocketTrust, reportable_allowlist_file_problem,
};
use agent_shim_door::keepers::{
    HeadroomStateFiles, providers_with_redirected_catalogue, resolve_serving_headroom_state,
};
use agent_shim_door::rc_self_host::rc_self_host_mint_facts;
use agent_shim_door::real_port::{
    read_front_door_listeners, real_front_door_listener_probes, real_is_process_running,
};
use agent_shim_door::state::{
    RealDoorFs, list_draining_front_doors, list_front_door_sessions, read_front_door_state,
};
use agent_shim_door::supervisor::{
    FrontDoorLiveness as DoorFrontDoorLiveness,
    FrontDoorSupervisorListing as DoorFrontDoorSupervisorListing, PsRun as DoorPsRun,
    list_front_door_supervisors,
};
use agent_shim_host::{dial_target_of, parse_url};
use agent_shim_net::dns::DoorLookup;
use agent_shim_net::probe::{AddressProbeTarget, probe_addresses_accept_sync};
use serde_json::Value;

use crate::headroom::commands::{real_front_door_liveness, real_process_command_line};
use crate::headroom::ensure::earlier_release_daemon;
use crate::headroom::supervisor::{current_headroom_allowlist_inputs, undetermined_front_doors};
use crate::launcher::real_ports::{
    CommandRunOptions, RealConfigFs, RealCredentialPort, RealFarmFs, RealRunPort,
    default_versions_dir, find_executable_in_dir, resolve_home_dir, resolve_real_claude_binary,
};
use crate::parse::Parsed;

use super::error::{CliError, EXIT_FAILURE};
use super::format::{CliContext, print_json};
use super::parsers::is_time_zone;
use super::route::{offered_here, override_target_ports};
use super::shim::resolve_own_executable_path;

const MAX_FORWARDING_SCRIPT_BYTES: u64 = 8192;

/// Callback probing a slice of `(url, timeout_ms)` listener targets.
pub type DoctorProbeBaseUrlsFn<'a> = &'a dyn Fn(&[(&str, u64)]) -> Vec<ListenerVerdict>;

/// Callback returning health readings for currently serving front door listeners.
pub type DoctorServingDoorListenersFn<'a> =
    &'a dyn Fn(&LayoutPaths) -> Vec<FrontDoorListenerReading>;

/// Injected OS, process, network, and binary-discovery ports for `agent-shim doctor`.
pub struct DoctorCommandPorts<'a> {
    pub command_run: &'a dyn CommandRunPort,
    pub probe_base_urls: Option<DoctorProbeBaseUrlsFn<'a>>,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub process_command_line: &'a dyn Fn(u32) -> Option<String>,
    pub front_door_liveness: &'a dyn Fn(&[u32]) -> DoorFrontDoorLiveness,
    pub front_door_supervisors: Option<&'a dyn Fn(u32) -> FrontDoorSupervisorListing>,
    pub serving_door_listeners: Option<DoctorServingDoorListenersFn<'a>>,
    pub binary_discovery: Option<DoctorBinaryDiscovery>,
    pub own_executable_path: Option<String>,
    pub platform: &'a str,
    pub uid: Option<u32>,
}

const fn current_node_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn current_posix_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(agent_shim_os::current_uid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn io_error_code(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::PermissionDenied => "EACCES".to_owned(),
        io::ErrorKind::IsADirectory => "EISDIR".to_owned(),
        io::ErrorKind::InvalidData => "EINVAL".to_owned(),
        _ => RealConfigFs
            .fault_code(err)
            .unwrap_or_else(|| err.to_string()),
    }
}

fn read_for_doctor(path: &Path) -> DoctorFileInput {
    let path_str = path.to_string_lossy().into_owned();
    match std::fs::read_to_string(path) {
        Ok(raw) => DoctorFileInput {
            path: path_str,
            raw: Some(raw),
            unreadable: None,
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => DoctorFileInput {
            path: path_str,
            raw: None,
            unreadable: None,
        },
        Err(err) => DoctorFileInput {
            path: path_str,
            raw: None,
            unreadable: Some(io_error_code(&err)),
        },
    }
}

fn read_versions_dir_entries(dir: &Path) -> Vec<VersionsDirEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let full = entry.path();
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        #[cfg(unix)]
        let is_executable = {
            use std::os::unix::fs::PermissionsExt;
            (meta.permissions().mode() & 0o111) != 0
        };
        #[cfg(not(unix))]
        let is_executable = true;
        out.push(VersionsDirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_file: meta.is_file(),
            is_executable,
            size_bytes: meta.len(),
        });
    }
    out
}

fn list_json_stems(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".json").map(str::to_owned)
        })
        .collect();
    names.sort();
    names
}

fn realpath_or_self(target: &Path) -> PathBuf {
    agent_shim_host::real_path(target).unwrap_or_else(|_| target.to_path_buf())
}

fn parse_exec_forwarding_script(script: &str) -> Option<String> {
    let mut lines = script.lines();
    let shebang = lines.next()?;
    if shebang.trim_end_matches('\r') != "#!/bin/sh" {
        return None;
    }
    let exec_line = lines.next()?.trim_end_matches('\r');
    if let Some(next) = lines.next()
        && !next.is_empty()
    {
        return None;
    }
    let body = exec_line.strip_prefix("exec ")?.strip_suffix(" \"$@\"")?;
    if !body.starts_with('/') || body.len() <= 1 {
        return None;
    }
    let valid = body[1..]
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'+' | b'-'));
    valid.then(|| body.to_owned())
}

fn resolve_mise_dispatcher(
    target: &Path,
    path_dirs: &[PathBuf],
    env: &BTreeMap<String, String>,
    trusted_executable: &Path,
) -> Option<PathBuf> {
    let executable = realpath_or_self(target);
    let trusted_mise = trusted_executable
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("mise");
    if executable.file_name().and_then(|s| s.to_str()) != Some("mise")
        || realpath_or_self(&trusted_mise) != executable
    {
        return None;
    }
    let target_name = target.file_name().and_then(|s| s.to_str())?;
    let exe_str = executable.to_string_lossy();
    let res = RealRunPort.run_with_options(
        &exe_str,
        &["which", target_name],
        &CommandRunOptions {
            env: Some(env.clone()),
            timeout_ms: Some(STEP_TIMEOUT_MISE_LOOKUP_MS),
            cwd: None,
            interactive: false,
        },
    );
    if res.error.is_some() || res.timed_out {
        return None;
    }
    let stdout = res.stdout.trim();
    if res.status == Some(0) && !stdout.is_empty() {
        return Some(PathBuf::from(stdout));
    }
    if !res.stderr.contains("not currently active") {
        return None;
    }
    for dir in path_dirs {
        if let Some(candidate) = find_executable_in_dir(dir, target_name, env)
            && realpath_or_self(&candidate) != executable
        {
            if let Ok(meta) = std::fs::metadata(&candidate)
                && meta.len() <= MAX_FORWARDING_SCRIPT_BYTES
                && let Ok(script) = std::fs::read_to_string(&candidate)
                && let Some(forwarded) = parse_exec_forwarding_script(&script)
            {
                return Some(PathBuf::from(forwarded));
            }
            return Some(candidate);
        }
    }
    None
}

fn real_probe_base_urls(targets: &[(&str, u64)]) -> Vec<ListenerVerdict> {
    let mut out = vec![ListenerVerdict::Err("probe did not run".to_owned()); targets.len()];
    let mut valid_indices = Vec::new();
    let mut addr_targets = Vec::new();

    for (idx, (url, timeout_ms)) in targets.iter().enumerate() {
        match dial_target_of(url) {
            Ok((host, port)) => {
                valid_indices.push(idx);
                addr_targets.push(AddressProbeTarget {
                    host,
                    port,
                    timeout: Duration::from_millis(*timeout_ms),
                });
            }
            Err(reason) => {
                out[idx] = ListenerVerdict::Err(reason);
            }
        }
    }

    if addr_targets.is_empty() {
        return out;
    }

    let lookup = match DoorLookup::system() {
        Ok(l) => Arc::new(l),
        Err(err) => {
            let reason = format!("DNS setup failed: {err}");
            for idx in valid_indices {
                out[idx] = ListenerVerdict::Err(reason.clone());
            }
            return out;
        }
    };

    let port_base = usize::try_from(std::process::id()).ok();
    let verdicts = probe_addresses_accept_sync(&addr_targets, lookup, port_base);
    for (idx, verdict) in valid_indices.into_iter().zip(verdicts) {
        out[idx] = match verdict {
            agent_shim_net::probe::ListenerVerdict::Ok => ListenerVerdict::Ok,
            agent_shim_net::probe::ListenerVerdict::Failed { reason } => {
                ListenerVerdict::Err(reason)
            }
        };
    }
    out
}

fn live_front_door_supervisors(uid: u32) -> FrontDoorSupervisorListing {
    let uid_str = uid.to_string();
    let res = RealRunPort.run_with_options(
        "ps",
        &["-U", &uid_str, "-o", "pid=,command="],
        &CommandRunOptions {
            timeout_ms: Some(STEP_TIMEOUT_PROCESS_TABLE_MS),
            ..CommandRunOptions::default()
        },
    );
    match list_front_door_supervisors(
        |_prog, _args| DoorPsRun {
            status: res.status,
            stdout: res.stdout.clone(),
            stderr: res.stderr.clone(),
            error: res.error.clone(),
        },
        uid,
    ) {
        DoorFrontDoorSupervisorListing::Ok { pids } => FrontDoorSupervisorListing::Ok { pids },
        DoorFrontDoorSupervisorListing::Err { message } => FrontDoorSupervisorListing::Err(message),
    }
}

fn live_serving_door_listeners(paths: &LayoutPaths) -> Vec<FrontDoorListenerReading> {
    let state = read_front_door_state(&RealDoorFs, Path::new(&paths.frontdoor_state_file), false)
        .ok()
        .flatten()
        .unwrap_or_default();
    let alive = state.supervisor_pid.is_some_and(real_is_process_running);
    let probes = real_front_door_listener_probes(paths.clone());
    read_front_door_listeners(&state, alive, &probes)
        .into_iter()
        .map(|r| FrontDoorListenerReading {
            listener: r.listener,
            port: r.port,
            ok: r.ok,
            reason: r.reason,
            elapsed_ms: r.elapsed_ms,
        })
        .collect()
}

fn current_catalogue_settings(paths: &LayoutPaths, name: &str) -> Option<String> {
    let path = catalogue_settings_path(&paths.catalogue_dir, name);
    let raw = std::fs::read_to_string(path).ok()?;
    parse_catalogue_settings(Some(&raw)).map(|digest| digest.settings)
}

fn live_own_executable_path(ctx: &CliContext<'_>) -> String {
    let argv0 = std::env::args().next();
    let exec_path = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-shim"));
    let find_exec = |dir: &Path, name: &str| find_executable_in_dir(dir, name, &ctx.env);
    resolve_own_executable_path(argv0.as_deref(), &exec_path, &ctx.cwd, &ctx.env, &find_exec)
}

/// The ports `doctor` reads the machine through.
#[must_use]
pub fn live_doctor_ports() -> DoctorCommandPorts<'static> {
    DoctorCommandPorts {
        command_run: &RealRunPort,
        probe_base_urls: Some(&real_probe_base_urls),
        is_running: &real_is_process_running,
        process_command_line: &real_process_command_line,
        front_door_liveness: &real_front_door_liveness,
        front_door_supervisors: Some(&live_front_door_supervisors),
        serving_door_listeners: Some(&live_serving_door_listeners),
        binary_discovery: None,
        own_executable_path: None,
        platform: current_node_platform(),
        uid: current_posix_uid(),
    }
}

/// Executes `agent-shim doctor` against live OS/process/network ports.
///
/// # Errors
///
/// Returns [`CliError`] on unexpected store failure or [`CliError::SilentExit`] (`1`) when checks fail.
pub fn handle_doctor(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    handle_doctor_with_ports(parsed, ctx, &live_doctor_ports())
}

/// Executes `agent-shim doctor` using injected test or live ports.
///
/// # Errors
///
/// Returns [`CliError`] on unexpected filesystem error or [`CliError::SilentExit`] (`1`) when `report.ok` is `false`.
pub fn handle_doctor_with_ports(
    parsed: &Parsed,
    ctx: &mut CliContext<'_>,
    ports: &DoctorCommandPorts<'_>,
) -> Result<(), CliError> {
    let report = collect_doctor_report(ctx, ports)?;
    if parsed.flag("json") {
        print_json(&mut ctx.io, &doctor_report_to_json(&report));
    } else {
        for line in format_doctor_report(&report) {
            ctx.io.out_line(&line);
        }
    }

    if !report.ok {
        return Err(CliError::SilentExit(EXIT_FAILURE));
    }
    Ok(())
}

/// The report `doctor` prints, which the front door answers `doctor.run` with too.
///
/// # Errors
///
/// Returns [`CliError`] on unexpected filesystem error.
#[allow(clippy::too_many_lines)]
pub fn collect_doctor_report(
    ctx: &CliContext<'_>,
    ports: &DoctorCommandPorts<'_>,
) -> Result<DoctorReport, CliError> {
    let home = resolve_home_dir(&ctx.env);

    let dir_listing = list_identity_directories(&RealConfigFs, &ctx.paths)?;
    let records = identity_records(&RealConfigFs, &ctx.paths)?;

    let displaced_records: Vec<_> = records
        .iter()
        .filter(|record| {
            !identity_id_exists(&RealConfigFs, &ctx.paths, &record.id).unwrap_or(false)
                && !dir_listing
                    .unreachable
                    .iter()
                    .any(|entry| entry.name == record.id)
        })
        .cloned()
        .collect();
    let displaced_ids: BTreeSet<&str> = displaced_records.iter().map(|r| r.id.as_str()).collect();
    let record_ids: BTreeSet<&str> = records.iter().map(|r| r.id.as_str()).collect();

    let mut identities = Vec::new();
    let farm_fs = RealFarmFs::new();
    let mut farm_links = Vec::new();
    let mut usage_snapshots: BTreeMap<String, UsageSnapshot> = BTreeMap::new();

    for id in &dir_listing.names {
        if displaced_ids.contains(id.as_str()) {
            continue;
        }
        let farm_root = join_path(&ctx.paths.identities_dir, id);
        let identity_path = join_path(&farm_root, IDENTITY_FILE);
        if !record_ids.contains(id.as_str()) && Path::new(&identity_path).exists() {
            continue;
        }
        let name = records
            .iter()
            .find(|r| r.id == *id)
            .and_then(|r| r.name.clone())
            .unwrap_or_else(|| id.clone());
        let file = read_for_doctor(Path::new(&identity_path));
        let credentials_file_present = Path::new(&credentials_file_path(&farm_root)).exists();
        let account =
            read_account_metadata_strict(&RealConfigFs, Path::new(&ctx.paths.identities_dir), id)
                .ok()
                .flatten();
        if let Ok(Some(snapshot)) =
            read_usage_snapshot(&RealConfigFs, Path::new(&ctx.paths.usage_snapshots_dir), id)
        {
            usage_snapshots.insert(name.clone(), snapshot);
        }
        farm_links.push(DoctorFarmLinksInput {
            name: name.clone(),
            id: id.clone(),
            dangling: dangling_farm_links(&farm_fs, &farm_root)
                .map_err(|fault| CliError::Failure(fault.to_string()))?
                .into_iter()
                .map(|d| DanglingFarmLink {
                    rel: d.rel,
                    target: d.target,
                })
                .collect(),
        });
        identities.push(DoctorIdentityInput {
            name,
            id: id.clone(),
            path: file.path,
            raw: file.raw,
            unreadable: file.unreadable,
            farm_root,
            credentials_file_present,
            account,
        });
    }

    let config_profiles: Vec<DoctorConfigProfileInput> =
        list_json_stems(Path::new(&ctx.paths.config_profiles_dir))
            .into_iter()
            .map(|name| {
                let path = join_path(&ctx.paths.config_profiles_dir, &format!("{name}.json"));
                let file = read_for_doctor(Path::new(&path));
                DoctorConfigProfileInput {
                    name,
                    path: file.path,
                    raw: file.raw,
                    unreadable: file.unreadable,
                }
            })
            .collect();

    let providers: Vec<DoctorProviderInput> = list_json_stems(Path::new(&ctx.paths.providers_dir))
        .into_iter()
        .map(|name| {
            let path = join_path(&ctx.paths.providers_dir, &format!("{name}.json"));
            let file = read_for_doctor(Path::new(&path));
            DoctorProviderInput {
                name,
                path: file.path,
                raw: file.raw,
                unreadable: file.unreadable,
            }
        })
        .collect();

    let own_executable_path = ports
        .own_executable_path
        .clone()
        .unwrap_or_else(|| live_own_executable_path(ctx));

    let binary_discovery = ports.binary_discovery.clone().unwrap_or_else(|| {
        match resolve_real_claude_binary(&ctx.paths, &ctx.env, None, None) {
            Ok(binary) => DoctorBinaryDiscovery::Ok(binary),
            Err(err) => DoctorBinaryDiscovery::Err(err.to_string()),
        }
    });

    let shim_read = read_for_doctor(Path::new(&ctx.paths.claude_shim_file));
    let (shim_state, shim_problem) = if let Some(ref code) = shim_read.unreadable {
        (
            None,
            Some(unreadable_message(&ctx.paths.claude_shim_file, code)),
        )
    } else if let Some(ref raw) = shim_read.raw {
        match serde_json::from_str::<Value>(raw) {
            Ok(val) => match ClaudeShimState::from_json(&val) {
                Ok(parsed_shim) => (Some(parsed_shim), None),
                Err(msg) => (None, Some(msg)),
            },
            Err(_) => (
                None,
                Some(format!("{} is not valid JSON.", ctx.paths.claude_shim_file)),
            ),
        }
    } else {
        (None, None)
    };
    let claude_shim = DoctorClaudeShimInput {
        target_exists: shim_state
            .as_ref()
            .is_some_and(|s| Path::new(&s.target_path).exists()),
        state: shim_state.clone(),
        problem: shim_problem,
    };

    let path_dirs: Vec<PathBuf> = ctx
        .env
        .get("PATH")
        .map(|s| {
            std::env::split_paths(s)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let find_exec = |dir: &Path, name: &str| find_executable_in_dir(dir, name, &ctx.env);
    let own_exe_path = Path::new(&own_executable_path);
    let is_win = ports.platform == "win32";
    let agent_shim_target_dir = own_exe_path.parent().unwrap_or_else(|| Path::new(""));
    let agent_shim_filename = command_filename(&own_executable_path, "agent-shim", is_win);
    let raw_agent_shim_shadow = find_path_shadow(
        &path_dirs,
        agent_shim_target_dir,
        &agent_shim_filename,
        &find_exec,
    );
    let agent_shim_shadow = refine_path_shadow(
        raw_agent_shim_shadow,
        own_exe_path,
        &realpath_or_self,
        Some(&|target| resolve_mise_dispatcher(target, &path_dirs, &ctx.env, own_exe_path)),
    );

    let claude_shadow: Option<PathShadowStatus> = shim_state.as_ref().map(|shim| {
        let target_path = Path::new(&shim.target_path);
        let target_dir = target_path.parent().unwrap_or_else(|| Path::new(""));
        let target_file = target_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("claude");
        let raw_shadow = find_path_shadow(&path_dirs, target_dir, target_file, &find_exec);
        refine_path_shadow(
            raw_shadow,
            target_path,
            &realpath_or_self,
            Some(&|target| resolve_mise_dispatcher(target, &path_dirs, &ctx.env, target_path)),
        )
    });

    let path_resolution = DoctorPathResolution {
        own_executable_path,
        agent_shim: agent_shim_shadow,
        claude: claude_shadow,
    };

    let catalogue_settings: BTreeMap<String, Option<String>> = providers
        .iter()
        .map(|entry| {
            (
                entry.name.clone(),
                current_catalogue_settings(&ctx.paths, &entry.name),
            )
        })
        .collect();
    let catalogue_redirects =
        providers_with_redirected_catalogue(Arc::new(RealDoorFs), &ctx.paths, &catalogue_settings);

    let rename_journals = list_rename_journals(&RealConfigFs, &ctx.paths.identity_renames_dir)?;
    let displaced_inputs: Vec<DisplacedIdentityRecord> = displaced_records
        .into_iter()
        .map(|r| DisplacedIdentityRecord {
            directory_present: Path::new(&ctx.paths.identities_dir).join(&r.id).exists(),
            id: r.id,
            name: r.name,
        })
        .collect();
    let name_renames: Vec<(String, String)> = unfinished_name_renames(&RealConfigFs, &ctx.paths)?
        .into_iter()
        .map(|rec| {
            let desc = describe_interrupted_name_rename(&RealConfigFs, &ctx.paths, &rec)?;
            Ok((rec.from, desc))
        })
        .collect::<Result<_, ConfigStoreError>>()?;
    let stray_name_rename_files: Vec<String> =
        stray_name_rename_record_files(&RealConfigFs, &ctx.paths)?
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
    let identity_records_input = DoctorIdentityRecordsInput {
        all: records,
        displaced: displaced_inputs,
        name_renames,
        stray_name_rename_files,
    };

    let provider_aliases = read_for_doctor(Path::new(&ctx.paths.provider_aliases_file));
    let chatgpt_sign_in = read_for_doctor(Path::new(&ctx.paths.chatgpt_sign_in_file));
    let directory_rules = read_for_doctor(Path::new(&ctx.paths.directory_rules_file));
    let global_config = read_for_doctor(Path::new(&ctx.paths.global_config_file));
    let route_overrides = read_for_doctor(Path::new(&ctx.paths.route_overrides_file));
    let categories_local = read_for_doctor(Path::new(&ctx.paths.categories_local_file));
    let active_identity = read_for_doctor(Path::new(&ctx.paths.active_identity_file));

    let models: Option<Value> = read_global_config(&RealConfigFs, &ctx.paths, &is_time_zone)
        .ok()
        .flatten()
        .and_then(|o| o.value.get("models").cloned());
    let model_targets = offered_here(ctx)?;

    let versions_entries = read_versions_dir_entries(&default_versions_dir(&home));
    let installed_claude_versions = installed_versions(&versions_entries);

    let cred_port = RealCredentialPort::with_cache(ctx.paths.clone(), &home);
    let credential_cache = cred_port.cache();

    let allowlist_read = read_for_doctor(Path::new(&ctx.paths.headroom_allowlist_file));
    let allowlist_content = allowlist_read.raw.clone();
    let allowlist_inputs =
        current_headroom_allowlist_inputs(&RealDoorFs, &ctx.paths, ports.front_door_liveness)
            .map_err(CliError::Failure)?;
    let state_files = HeadroomStateFiles {
        state_file: PathBuf::from(&ctx.paths.headroom_state_file),
        legacy_state_file: PathBuf::from(&ctx.paths.headroom_legacy_state_file),
    };
    let serving_headroom =
        resolve_serving_headroom_state(&RealDoorFs, &state_files, ports.is_running);
    let serving_state = serving_headroom.as_ref().map(|s| &s.state);
    let serving_daemon = serving_state.and_then(|st| {
        let pid = st.headroom_pid?;
        let sock = st.socket_path.as_deref()?;
        (ports.is_running)(pid).then_some((pid, sock))
    });
    let serving_earlier_release = serving_daemon.and_then(|(pid, sock)| {
        let cmdline = (ports.process_command_line)(pid);
        earlier_release_daemon(
            Arc::new(RealDoorFs),
            &ctx.paths,
            cmdline.as_deref(),
            sock,
            serving_state.and_then(|s| s.allowlist_hash.as_deref()),
        )
    });
    let headroom_state_path: &str = serving_headroom
        .as_ref()
        .and_then(|s| s.path.to_str())
        .unwrap_or(ctx.paths.headroom_state_file.as_str());
    let headroom_state_file = read_for_doctor(Path::new(headroom_state_path));

    let allowlist_file_problem = if let Some(ref code) = allowlist_read.unreadable {
        Some(AllowlistFileProblem {
            message: format!("it cannot be read ({code})"),
            repairable: false,
        })
    } else if serving_earlier_release.is_none() {
        reportable_allowlist_file_problem(
            Path::new(&ctx.paths.headroom_allowlist_file),
            &RealHeadroomSocketTrust,
            serving_state
                .and_then(|s| s.allowlist_hash.as_deref())
                .is_some(),
        )
        .map(|p| AllowlistFileProblem {
            message: p.message,
            repairable: p.repairable,
        })
    } else {
        None
    };

    let allowlist_drift = diagnose_allowlist_drift(
        &allowlist_inputs.front_door_origins,
        allowlist_content.as_deref(),
        serving_state.and_then(|s| s.allowlist_hash.as_deref()),
        serving_earlier_release.map(|er| EarlierReleaseDaemon {
            admits_serving_door: er.admits_serving_door,
        }),
    );
    let undetermined: Vec<UndeterminedFrontDoor> = undetermined_front_doors(&allowlist_inputs)
        .into_iter()
        .map(|u| UndeterminedFrontDoor {
            pid: u.pid,
            origin: u.origin,
            reason: u.reason,
        })
        .collect();

    let headroom = DoctorHeadroomInput {
        state: headroom_state_file,
        is_running: ports.is_running,
        allowlist: Some(DoctorHeadroomAllowlist {
            drift: allowlist_drift,
            file: ctx.paths.headroom_allowlist_file.clone(),
            log_path: ctx.paths.headroom_log_path.clone(),
            undetermined_front_doors: undetermined,
            file_problem: allowlist_file_problem,
        }),
    };

    let unlisted = |dir: &str| {
        let dir = dir.to_owned();
        move |err: std::io::Error| CliError::Failure(format!("could not list {dir}: {err}"))
    };
    let read_front_door = |uid: u32| -> Result<DoctorFrontDoorInput, CliError> {
        let fd_state = read_for_doctor(Path::new(&ctx.paths.frontdoor_state_file));
        let supervisors = match ports.front_door_supervisors {
            Some(f) => f(uid),
            None => live_front_door_supervisors(uid),
        };
        let live_sessions =
            list_front_door_sessions(&RealDoorFs, Path::new(&ctx.paths.frontdoor_sessions_dir))
                .map_err(unlisted(&ctx.paths.frontdoor_sessions_dir))?
                .into_iter()
                .filter(|s| (ports.is_running)(s.pid))
                .map(|s| FrontDoorSessionSummary {
                    pid: s.pid,
                    started_at: s.started_at,
                    supervisor_pid: s.supervisor_pid,
                })
                .collect();
        let draining = list_draining_front_doors(
            &RealDoorFs,
            Path::new(&ctx.paths.frontdoor_draining_dir),
            ports.is_running,
        )
        .map_err(unlisted(&ctx.paths.frontdoor_draining_dir))?;
        let listeners = Some(match ports.serving_door_listeners {
            Some(f) => f(&ctx.paths),
            None => live_serving_door_listeners(&ctx.paths),
        });
        let rc_self_host_mint = rc_self_host_mint_facts(
            &RealDoorFs,
            Path::new(&ctx.paths.identities_dir),
            Path::new(&ctx.paths.frontdoor_dir),
        )
        .map(|f| RcSelfHostMintFacts {
            attributable: f.attributable,
            holders: f.holders,
        });
        Ok(DoctorFrontDoorInput {
            state: fd_state,
            supervisors,
            live_sessions,
            draining,
            listeners,
            rc_self_host_mint,
        })
    };
    let front_door = ports.uid.map(read_front_door).transpose()?;

    let make_selector_ports = |route_provider: Option<&str>| -> Box<dyn SelectorPorts> {
        Box::new(override_target_ports(
            model_targets.clone(),
            ctx,
            route_provider.map(str::to_owned),
            models.as_ref(),
        ))
    };

    Ok(run_doctor(&RunDoctorParams {
        env: &ctx.env,
        is_time_zone: &is_time_zone,
        parse_url: &parse_url,
        installed_claude_versions: Some(&installed_claude_versions),
        credential_cache: credential_cache.as_ref(),
        chatgpt_sign_in: Some(&chatgpt_sign_in),
        identities: &identities,
        farm_links: Some(&farm_links),
        usage_snapshots: Some(&usage_snapshots),
        config_profiles: &config_profiles,
        providers: &providers,
        provider_aliases: Some(&provider_aliases),
        probe_base_urls: ports.probe_base_urls,
        catalogue_redirects: Some(&catalogue_redirects),
        rename_journals: Some(&rename_journals),
        unreachable_identities: Some(&dir_listing.unreachable),
        identity_records: Some(&identity_records_input),
        directory_rules: &directory_rules,
        global_config: &global_config,
        models: models.as_ref(),
        model_targets: Some(&model_targets),
        route_overrides: Some(&route_overrides),
        route_override_target_ports: Some(&make_selector_ports),
        categories_local: &categories_local,
        active_identity: &active_identity,
        binary_discovery: &binary_discovery,
        claude_shim: &claude_shim,
        path_resolution: &path_resolution,
        root_path: &ctx.paths.root,
        run: Some(ports.command_run),
        platform: ports.platform,
        headroom,
        front_door,
    }))
}
