//! Complete Claude launch decision, dry resolution, preparation, execution, native bypass, headless `with_identity_claude`, and terminal flow.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_shim_claude_print::{AbortHandle, AbortSignal, ClaudePrintLaunch};
use agent_shim_core::check_report::{
    InjectedCredential, evaluate_ambient_credential_guard, launch_environment, parse_env_bool,
};
use agent_shim_core::classify::shipped_map;
use agent_shim_core::config_parse::parse_global_config;
use agent_shim_core::config_shapes::category_classification_overlay_result;
use agent_shim_core::config_store::{
    ConfigFs, ConfigStoreError, read_cascade_file, read_json_file,
};
use agent_shim_core::credentials::{
    CREDENTIAL_UNAVAILABLE_EXIT, CredentialBlock, CredentialPort, CredentialResolution,
    CredentialSummary, CredentialTarget, ResolveCredentialParams, ResolvedCredential,
    credential_variables, describe_source, resolve_credential, summarise_credential,
};
use agent_shim_core::identity_rename::journal::missing_identity_remedy;
use agent_shim_core::launcher_core::argv::{
    ParsedLauncherArgv, ProviderArg, check_native_launch_conflicts, parse_launcher_argv,
    split_extra_flags,
};
use agent_shim_core::launcher_core::claude_session::{
    SupervisedLaunch, has_settings_argument, merge_settings, resumed_context_tokens,
    with_launcher_settings, with_supervision,
};
use agent_shim_core::launcher_core::claude_subcommand::is_claude_subcommand;
use agent_shim_core::launcher_core::cli_override::{BuildCliOverrideParams, build_cli_override};
use agent_shim_core::launcher_core::farm::{
    ClassificationPair, FarmFs, FarmLockOptions, RecoverFarmParams, ResyncFarmError,
    ResyncFarmParams, recover_farm_warning, resync_farm,
};
use agent_shim_core::launcher_core::flags::{
    BuildEnvParams, FrontDoorUpRef, HeadroomUpRef, HoldOutcome, HoldPort, IdentityCredentialRef,
    LAUNCH_CANCELLED_EXIT, LaunchFlagOverrides, LaunchHold, ResolvedLaunchFlags,
    ResolvedProviderRef, build_argv, build_env, build_flag_args, hold_before_launch,
    resolve_launch_flags, session_name_from_args,
};
use agent_shim_core::launcher_core::identity::{
    ConfigProfileDecision, DecideConfigProfileParams, DecideIdentityParams, IdentityDecision,
    LoadCascadeSourcesParams, decide_config_profile, decide_identity, load_cascade_sources,
    load_profile_source, read_directory_selections,
};
use agent_shim_core::launcher_core::launch_records::{
    LaunchRecordOwner, register_launch, unregister_launch,
};
use agent_shim_core::launcher_core::lock::IdentityLockError;
use agent_shim_core::launcher_core::report::{
    BillingFacts, DiagnosticLevel, DiagnosticLine, LastRanAs, LaunchPoolDecision, ReportRow,
    RoutingFacts, decision_rows, diagnostic_lines, farm_row, note_row, pinned_version_row,
    routing_rows,
};
use agent_shim_core::path_join::join_path;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::flatten::flatten_layers;
use agent_shim_core::resolve::types::Diagnostic;
use agent_shim_core::resolve::walk::{CliOverride, assemble_cascade};
use agent_shim_core::spawn_fault;
use agent_shim_core::stores::identities::{
    identity_cache_key, identity_id_of, read_active_identity, read_identity,
};
use agent_shim_core::stores::profiles::read_profile;
use agent_shim_core::system_fault::SystemFault;
use agent_shim_core::usage::ANTHROPIC_PROVIDER;
use agent_shim_core::usage::pick::Candidate;
use agent_shim_core::usage::pool_pick::PoolDefinition;
use agent_shim_core::usage::store::{read_account_metadata_strict, read_usage_snapshot};
use agent_shim_core::usage::windows::{AccountMetadata, UsageSnapshot, quota_warnings};
use agent_shim_core::version_discovery::{
    DiscoveredClaudeBinary, PinnedClaudeVersion, resolve_claude_version,
};
use agent_shim_door::keepers::remove_headroom_session;
use agent_shim_door::provider_route::parse_credential_block;
use agent_shim_door::real_port::{
    RealEnsuredFrontDoor, default_spawn_supervisor, real_ensure_front_door, real_is_process_alive,
    real_is_process_running, release_front_door_session, wait_for_catalogues,
};
use agent_shim_door::state::{FrontDoorSessionDetails, RealDoorFs, read_front_door_state};
use agent_shim_host::is_time_zone;
use agent_shim_host::tty_prompts::{PromptOption, PromptsPort, SelectParams, TtyPrompts};
use agent_shim_net::http_server::random_uuid_v4;
use serde_json::{Map, Value, json};

use crate::headroom::commands::real_ensure_headroom;

use super::picker::{
    PickerOutcome, RunIdentityPickerParams, run_identity_picker, valid_identity_names,
};
use super::pool::{
    ResolvePoolParams, environment_after_probes, member_provider_resolver, parse_pool_definitions,
    refresh_launch_pool_usage, resolve_pool_launch,
};
use super::provider::{
    ProviderNamingParams, ResolvedProvider, SelectedProvider, TargetsFn,
    build_model_picker_settings, is_router_provider, listed_provider_catalogues,
    offered_target_refs, resolve_provider, resolve_routed_provider_credentials, select_provider,
};
use super::real_ports::{
    IdentityNamesLockPorts, RealConfigFs, RealCredentialPort, RealFarmFs, RealHoldPort,
    RealRunPort, StartedProviderReachability, acquire_identity_names_lock, child_exit_code,
    configure_command_env, current_ppid, identity_sign_in, mark_launched_child, next_token,
    non_waiting_identity_names_lock_ports, now_epoch_ms, real_identity_names_lock_ports,
    refuse_launch_loop, resolve_claude_home, resolve_git_branch, resolve_git_root,
    resolve_home_dir, resolve_real_claude_binary, sleep_sync, sleep_sync_u64,
    start_provider_reachability, stored_login_usable,
};
use super::wizards::{
    KeychainLoginCheck, ProfileWizardMode, RealKeychainLoginCheck, ready_terminal_identity,
    run_identity_wizard, run_profile_wizard,
};
use super::{LaunchError, LogPort, RecordingLogPort, StdioLogPort};

/// Function callback releasing a launch registration or temporary control artifact idempotently.
pub type ReleaseFn = Box<dyn FnOnce() + Send>;

/// Discovers the real `claude` executable given an optional pinned version.
pub type ClaudeBinaryResolverFn<'a> =
    &'a dyn Fn(Option<&str>) -> Result<DiscoveredClaudeBinary, LaunchError>;

/// Ensures and releases the front-door daemon for a launch.
pub trait FrontDoorLaunchPort: Send + Sync {
    /// Ensures the front door is serving and registers `session`, returning a release callback.
    ///
    /// # Errors
    ///
    /// Returns a human-readable startup error string.
    fn ensure(
        &self,
        paths: &LayoutPaths,
        inherited_extra_ca_certs: Option<&str>,
        session: Option<FrontDoorSessionDetails>,
    ) -> Result<(RealEnsuredFrontDoor, ReleaseFn), String>;

    /// Waits for stale provider catalogues matching `supervisor_pid`, returning any warning text.
    fn wait_for_catalogues(
        &self,
        paths: &LayoutPaths,
        supervisor_pid: u32,
        env: &BTreeMap<String, String>,
        home: &str,
    ) -> Option<String>;
}

/// Production [`FrontDoorLaunchPort`] backed by `agent_shim_door::real_port`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFrontDoorLaunchPort;

impl FrontDoorLaunchPort for RealFrontDoorLaunchPort {
    fn ensure(
        &self,
        paths: &LayoutPaths,
        inherited_extra_ca_certs: Option<&str>,
        session: Option<FrontDoorSessionDetails>,
    ) -> Result<(RealEnsuredFrontDoor, ReleaseFn), String> {
        let ensured = real_ensure_front_door(
            paths,
            default_spawn_supervisor(),
            inherited_extra_ca_certs,
            session,
        )
        .map_err(|e| e.to_string())?;
        let paths_owned = paths.clone();
        let pid = std::process::id();
        let release: ReleaseFn = Box::new(move || {
            release_front_door_session(&paths_owned, pid);
        });
        Ok((ensured, release))
    }

    fn wait_for_catalogues(
        &self,
        paths: &LayoutPaths,
        supervisor_pid: u32,
        env: &BTreeMap<String, String>,
        home: &str,
    ) -> Option<String> {
        wait_for_catalogues(paths, supervisor_pid, env, Path::new(home))
    }
}

/// Ensured headroom proxy details passed into `build_env` and launch report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadroomLaunchUp {
    pub socket_path: String,
    pub project_id: String,
}

/// Ensures and releases headroom daemon routing.
pub trait HeadroomLaunchPort: Send + Sync {
    /// Starts or attaches to the headroom daemon and registers the current launcher PID,
    /// returning a release callback.
    ///
    /// # Errors
    ///
    /// Returns a human-readable startup error string.
    fn ensure(
        &self,
        paths: &LayoutPaths,
        cwd: &str,
        routes_provider: bool,
    ) -> Result<(HeadroomLaunchUp, ReleaseFn), String>;
}

/// Production [`HeadroomLaunchPort`] backed by `headroom::commands::real_ensure_headroom`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealHeadroomLaunchPort;

impl HeadroomLaunchPort for RealHeadroomLaunchPort {
    fn ensure(
        &self,
        paths: &LayoutPaths,
        cwd: &str,
        routes_provider: bool,
    ) -> Result<(HeadroomLaunchUp, ReleaseFn), String> {
        let up = real_ensure_headroom(paths, std::process::id(), routes_provider)
            .map_err(|e| e.to_string())?;
        let project_id = resolve_git_root(&RealRunPort, cwd).unwrap_or_else(|| cwd.to_owned());
        let sessions_dir = paths.headroom_sessions_dir.clone();
        let pid = std::process::id();
        let release: ReleaseFn = Box::new(move || {
            remove_headroom_session(&RealDoorFs, Path::new(&sessions_dir), pid);
        });
        Ok((
            HeadroomLaunchUp {
                socket_path: up.socket_path,
                project_id,
            },
            release,
        ))
    }
}

/// Subprocess spawn abstraction.
pub trait SpawnChildPort: Send + Sync {
    /// Spawns `bin` with `args` and `env` inheriting terminal stdio, returning POSIX exit code.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::Io`] if spawning fails.
    fn spawn_inherit(
        &self,
        bin: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<i32, LaunchError>;
}

/// Production [`SpawnChildPort`] inheriting stdio and marking `AGENT_SHIM_LAUNCHER_PID`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealSpawnChildPort;

impl SpawnChildPort for RealSpawnChildPort {
    fn spawn_inherit(
        &self,
        bin: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<i32, LaunchError> {
        let marked = mark_launched_child(env, std::process::id());
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        configure_command_env(&mut cmd, &marked);
        let status = cmd
            .status()
            .map_err(|err| LaunchError::Io(spawn_fault::failure("spawnSync", bin, &err)))?;
        Ok(child_exit_code(&status))
    }
}

/// Rewrites launcher pass-through arguments for a staged control plugin.
pub type ControlPluginArgsFn = Box<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

/// Staged in-process session control plugin returned by [`StageControlPluginHook`] (Commit #26).
pub struct StagedControlPlugin {
    pub args_for: ControlPluginArgsFn,
    pub release: Box<dyn FnOnce() + Send>,
}

/// Optional control-plugin staging hook (wired in Commit #26).
pub type StageControlPluginHook = Arc<
    dyn Fn(&[String], Option<&str>, bool, bool, &dyn Fn(&str)) -> Option<StagedControlPlugin>
        + Send
        + Sync,
>;

/// Non-blocking launch-time update check handle (Commit #27).
pub struct LaunchUpdateNotice {
    pub mark_child_started: Box<dyn FnOnce() + Send>,
}

/// Optional launch-time update check hook (wired in Commit #27).
pub type UpdateCheckHook = Arc<dyn Fn(&str, &Path) -> LaunchUpdateNotice + Send + Sync>;

/// Optional interactive pool supervision hook invoked by [`run_claude`] (wired in Commit #26).
pub type SuperviseHook =
    Arc<dyn Fn(&str, &BTreeMap<String, PoolDefinition>, &[String]) -> Option<i32> + Send + Sync>;

/// Farm runtime context passed to [`prepare_launch`] and [`resolve_launch`].
pub struct FarmRuntime<'a> {
    pub fs: &'a dyn FarmFs,
    pub claude_home: String,
    pub home: String,
    pub cwd: String,
    pub branch: Option<String>,
    pub branch_detached: Option<bool>,
    pub classification_defaults: Value,
    pub classification_overlay: Option<Value>,
    pub now_ms: &'a dyn Fn() -> f64,
    pub unique_suffix: String,
    pub pid: u32,
    pub is_running: &'a dyn Fn(u32) -> bool,
    pub sleep_u64: &'a dyn Fn(u64),
    pub sleep_f64: &'a dyn Fn(f64),
    pub stale_after_ms: Option<f64>,
    pub retry_delay_ms: Option<u64>,
    pub max_attempts: Option<usize>,
}

impl FarmRuntime<'_> {
    /// Builds [`FarmLockOptions`] from this runtime's clock and PID liveness checks.
    #[must_use]
    pub fn lock_options<'a>(&'a self, token: &'a str) -> FarmLockOptions<'a> {
        FarmLockOptions {
            pid: self.pid,
            token,
            is_running: self.is_running,
            sleep: self.sleep_u64,
            stale_after_ms: self.stale_after_ms,
            retry_delay_ms: self.retry_delay_ms,
            max_attempts: self.max_attempts,
        }
    }
}

/// Loads shipper classification defaults + optional validated `categories.local.json` overlay.
///
/// # Errors
///
/// Returns a refusal when the overlay exists and cannot be read or is not valid, since ignoring it would share what it hides.
pub fn load_classification(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
) -> Result<(Value, Option<Value>), LaunchError> {
    let overlay_path = Path::new(&paths.categories_local_file);
    let overlay = read_json_file(fs, overlay_path, &category_classification_overlay_result)
        .map_err(|error| LaunchError::refused(error.to_string()))?
        .map(|o| o.value);
    Ok((shipped_map(), overlay))
}

/// Summary of every decision made for a single launch.
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchDecision {
    pub identity: Option<String>,
    pub identity_id: Option<String>,
    pub identity_source: String,
    pub pool: Option<LaunchPoolDecision>,
    pub config_dir_escape_hatch: bool,
    pub config_dir: Option<String>,
    pub config_profile: Option<String>,
    pub config_profile_source: String,
    pub provider: Option<String>,
}

/// Dry read-only resolution describing what a launch would use without mutating disk or daemons.
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchResolution {
    pub decision: LaunchDecision,
    pub flags: ResolvedLaunchFlags,
    pub claude_version: Option<PinnedClaudeVersion>,
    pub bin: String,
    pub args: Vec<String>,
    pub credential_subject: Option<(String, String, CredentialSummary)>,
    pub routing_front_door: bool,
    pub routing_headroom: bool,
    pub environment: Vec<String>,
}

/// Optional lifecycle callbacks wired into [`LaunchPlan::from_parts`].
#[derive(Default)]
pub struct LaunchPlanCallbacks {
    pub hold: Option<Box<dyn FnOnce() -> HoldOutcome + Send>>,
    pub mark_started: Option<Box<dyn FnOnce() + Send>>,
    pub releases: Vec<ReleaseFn>,
}

/// Fully prepared launch plan ready to hold, spawn, and cleanly release.
pub struct LaunchPlan {
    pub bin: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub session_id: String,
    pub decision: LaunchDecision,
    hold_fn: Mutex<Option<Box<dyn FnOnce() -> HoldOutcome + Send>>>,
    mark_started_fn: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    releases: Mutex<Vec<ReleaseFn>>,
    released: AtomicBool,
}

impl std::fmt::Debug for LaunchPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchPlan")
            .field("bin", &self.bin)
            .field("args", &self.args)
            .field("session_id", &self.session_id)
            .field("decision", &self.decision)
            .finish_non_exhaustive()
    }
}

impl LaunchPlan {
    /// Constructs a [`LaunchPlan`] from resolved fields and lifecycle callbacks.
    #[must_use]
    pub fn from_parts(
        bin: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        session_id: String,
        decision: LaunchDecision,
        callbacks: LaunchPlanCallbacks,
    ) -> Self {
        Self {
            bin,
            args,
            env,
            session_id,
            decision,
            hold_fn: Mutex::new(callbacks.hold),
            mark_started_fn: Mutex::new(callbacks.mark_started),
            releases: Mutex::new(callbacks.releases),
            released: AtomicBool::new(false),
        }
    }

    /// Executes any configured `--delay` or `--pause` pre-launch hold (`LaunchHold`).
    #[must_use]
    pub fn hold(self) -> (Self, HoldOutcome) {
        let func = self.hold_fn.lock().ok().and_then(|mut g| g.take());
        let outcome = match func {
            Some(f) => f(),
            None => HoldOutcome::Go,
        };
        (self, outcome)
    }

    /// Suppresses late launch-time update notifications once the child takes over the terminal.
    pub fn mark_child_started(&self) {
        if let Ok(mut guard) = self.mark_started_fn.lock()
            && let Some(cb) = guard.take()
        {
            cb();
        }
    }

    /// Idempotently releases launch records, daemon sessions, and staged plugins.
    pub fn release(&self) {
        if self.released.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut guard) = self.releases.lock() {
            for release in guard.drain(..) {
                release();
            }
        }
    }
}

impl Drop for LaunchPlan {
    fn drop(&mut self) {
        self.release();
    }
}

/// Callback verifying whether a stored login (`(identity_id, claude_bin)`) is usable.
pub type UsableLoginCheckFn<'a> = &'a dyn Fn(&str, &str) -> Option<bool>;

/// All injected inputs to [`prepare_launch`] and [`resolve_launch`].
pub struct PrepareLaunchParams<'a> {
    pub paths: &'a LayoutPaths,
    pub fs: &'a dyn ConfigFs,
    pub env: &'a BTreeMap<String, String>,
    pub argv: &'a [String],
    pub is_pid_alive: &'a dyn Fn(u32) -> bool,
    pub log: &'a dyn LogPort,
    pub resolve_claude_binary: ClaudeBinaryResolverFn<'a>,
    pub picked_identity: Option<&'a str>,
    pub directory_pinned_identity: Option<&'a str>,
    pub directory_rule_config_profile: Option<&'a str>,
    pub cli_flag_config_profile: Option<&'a str>,
    pub global_default_config_profile: Option<&'a str>,
    pub pools: Option<&'a BTreeMap<String, PoolDefinition>>,
    pub farm: Option<&'a FarmRuntime<'a>>,
    pub names_lock: Option<&'a IdentityNamesLockPorts<'a>>,
    pub frontdoor: Option<&'a dyn FrontDoorLaunchPort>,
    pub headroom: Option<&'a dyn HeadroomLaunchPort>,
    pub credentials: Option<&'a dyn CredentialPort>,
    pub probe_reachability: bool,
    pub allow_missing_config_profile: bool,
    pub update_mode: Option<&'a str>,
    pub update_hook: Option<&'a UpdateCheckHook>,
    pub supervised: Option<&'a SupervisedLaunch>,
    pub hold: Option<Arc<dyn HoldPort + Send + Sync>>,
    pub has_stored_login: Option<&'a StoredLoginFn<'a>>,
    pub has_usable_login: Option<UsableLoginCheckFn<'a>>,
    pub stage_control_plugin: Option<&'a StageControlPluginHook>,
    pub provider_targets: Option<TargetsFn<'a>>,
    pub session_id_override: Option<String>,
}

/// Executes a clean `--native` passthrough launch.
///
/// # Errors
///
/// Returns [`LaunchError::Usage`] if `--native` is combined with any shim launch flag, or
/// [`LaunchError::Refused`] / [`LaunchError::Io`] on discovery or spawn failure.
pub fn run_native_launch(
    parsed: &ParsedLauncherArgv,
    env: &BTreeMap<String, String>,
    resolve_binary: ClaudeBinaryResolverFn<'_>,
    spawn: &dyn SpawnChildPort,
) -> Result<i32, LaunchError> {
    if let Err(conflict) = check_native_launch_conflicts(parsed) {
        return Err(LaunchError::Usage(conflict.to_string()));
    }
    let discovered = resolve_binary(None)?;
    spawn.spawn_inherit(&discovered.path, &parsed.rest, env)
}

/// Says why the launch is refused and ends it with `exit_code`, so the boundary does not say it again.
fn refuse(log: &dyn LogPort, message: &str, exit_code: i32) -> LaunchError {
    log.error(message);
    LaunchError::Reported { exit_code }
}

/// Ends a launch whose identity's resync lock could not be had: refused while another launcher holds it, and a failure when the system refused the lock file itself.
fn lock_refusal(log: &dyn LogPort, error: IdentityLockError) -> LaunchError {
    match error {
        IdentityLockError::Fs(fault) => LaunchError::Io(fault.to_string()),
        held => refuse(log, &held.to_string(), 1),
    }
}

/// Whether an identity (by its id) has a stored login, or why that cannot be told.
pub type StoredLoginFn<'a> = dyn Fn(&str) -> Result<bool, SystemFault> + 'a;

/// Logs a refusal the step below described, keeping its exit status. A store's failure is passed on, to be reported under the tool's name as any unexpected failure is.
fn reported(log: &dyn LogPort, error: LaunchError) -> LaunchError {
    match error {
        LaunchError::Store(_) => error,
        refusal => refuse(log, &refusal.to_string(), refusal.exit_code()),
    }
}

/// A file that could not be read, in the words Node uses for it, which are what agent-shim 18 reports.
pub(super) fn unread_file_message(error: &ConfigStoreError) -> String {
    match error {
        ConfigStoreError::Io {
            code: Some(code),
            path,
            ..
        } => SystemFault::read_message(code, &path.to_string_lossy())
            .unwrap_or_else(|| error.to_string()),
        other => other.to_string(),
    }
}

/// [`decide_identity`] over the active-identity file on disk, which is read only if the decision reaches it and refuses the launch when it cannot be.
pub(super) fn decide_from_disk(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    argv0_identity: Option<&str>,
    directory_pinned_identity: Option<&str>,
) -> Result<IdentityDecision, LaunchError> {
    let unread = std::cell::RefCell::new(None);
    let decision = decide_identity(&DecideIdentityParams {
        env,
        argv0_identity,
        directory_pinned_identity,
        read_active_identity_file: &|| {
            read_active_identity(fs, paths)
                .map_err(|error| *unread.borrow_mut() = Some(unread_file_message(&error)))
                .ok()
                .flatten()
        },
    });
    match unread.into_inner() {
        Some(message) => Err(LaunchError::refused(message)),
        None => decision.map_err(|error| LaunchError::refused(error.to_string())),
    }
}

pub(super) fn load_cascade<'a>(
    fs: &'a dyn ConfigFs,
    paths: &'a LayoutPaths,
    home: &'a str,
    cwd: &'a str,
    base_config_profile: Option<String>,
    cli_override: Option<CliOverride>,
) -> Result<agent_shim_core::launcher_core::identity::LoadedCascadeSources, LaunchError> {
    let is_readable = |dir: &str| std::fs::read_dir(dir).is_ok();
    load_cascade_sources(&LoadCascadeSourcesParams {
        fs,
        paths,
        home,
        cwd,
        is_time_zone: &is_time_zone,
        is_readable: &is_readable,
        base_config_profile,
        cli_override,
    })
    .map_err(|e| LaunchError::refused(unread_file_message(&e)))
}

struct ResolvedCascadeLayer {
    launch: Option<Value>,
    models: Option<Value>,
    diagnostics: Vec<Diagnostic>,
    global_config: Option<Value>,
}

fn resolve_cascade_layer<'a>(
    fs: &'a dyn ConfigFs,
    paths: &'a LayoutPaths,
    home: &'a str,
    cwd: &'a str,
    config_profile: Option<&str>,
    cli_override: Option<CliOverride>,
) -> Result<ResolvedCascadeLayer, LaunchError> {
    let loaded = load_cascade(
        fs,
        paths,
        home,
        cwd,
        config_profile.map(str::to_owned),
        cli_override,
    )?;
    let profile_err: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
    let load_profile = |name: &str| match load_profile_source(fs, paths, name) {
        Ok(src) => src,
        Err(err) => {
            let mut g = profile_err.borrow_mut();
            if g.is_none() {
                *g = Some(err.to_string());
            }
            None
        }
    };
    let input = loaded.as_cascade_input(&load_profile);
    let assembled = assemble_cascade(&input);
    if let Some(err) = profile_err.into_inner() {
        return Err(LaunchError::refused(err));
    }
    let flattened = flatten_layers(&assembled.layers, home)
        .map_err(|e| LaunchError::refused(format!("{}: {}", e.name(), e.message())))?;
    let mut diagnostics = assembled.diagnostics;
    diagnostics.extend(flattened.diagnostics);
    Ok(ResolvedCascadeLayer {
        launch: (!flattened.launch.is_empty()).then_some(Value::Object(flattened.launch)),
        models: flattened.models,
        diagnostics,
        global_config: loaded.global_config,
    })
}

fn warn_superseded_config_dir(
    log: &dyn LogPort,
    fs: &dyn ConfigFs,
    superseded: Option<&str>,
    identity: &str,
    identity_dir: &str,
) {
    let Some(prev) = superseded else {
        return;
    };
    if prev == identity_dir || fs.same_directory(Path::new(prev), Path::new(identity_dir)) {
        return;
    }
    log.warn(&format!(
        "agent-shim: the identity named on the command line outranks the inherited CLAUDE_CONFIG_DIR {prev}; running as {identity} in {identity_dir}"
    ));
}

fn parse_credential_block_for(
    subject: &str,
    val: Option<&Value>,
) -> Result<Option<CredentialBlock>, LaunchError> {
    let Some(raw) = val.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    parse_credential_block(raw).map(Some).ok_or_else(|| {
        LaunchError::refused(format!(
            "agent-shim: {subject} has an invalid credential block"
        ))
    })
}

fn target_var_name(target: CredentialTarget) -> &'static str {
    match target {
        CredentialTarget::Bearer => "ANTHROPIC_AUTH_TOKEN",
        CredentialTarget::ApiKey => "ANTHROPIC_API_KEY",
        CredentialTarget::OauthToken => "CLAUDE_CODE_OAUTH_TOKEN",
    }
}

fn print_diagnostic_lines(log: &dyn LogPort, lines: &[DiagnosticLine], errors_as_warnings: bool) {
    for line in lines {
        if line.severity == DiagnosticLevel::Error && !errors_as_warnings {
            log.error(&line.text);
        } else {
            log.warn(&line.text);
        }
    }
}

struct DecidedLaunch {
    identity_decision: IdentityDecision,
    identity_label: Option<String>,
    pool_pick: Option<LaunchPoolDecision>,
    pool_ranking: Option<Vec<Candidate>>,
    last_ran_as: Option<LastRanAs>,
    billing_login: Option<AccountMetadata>,
    billing_snapshot: Option<UsageSnapshot>,
    billing_provider: Option<String>,
    billing_now_ms: f64,
    config_dir_escape_hatch: bool,
    env: BTreeMap<String, String>,
    farm_identity: Option<String>,
    config_profile_decision: ConfigProfileDecision,
    provider: Option<SelectedProvider>,
    resolved_provider: Option<ResolvedProvider>,
    identity_credential_block: Option<CredentialBlock>,
    identity_credential: Option<ResolvedCredential>,
    pinned_version: Option<PinnedClaudeVersion>,
    notes: Vec<String>,
    flags: ResolvedLaunchFlags,
    models: Option<Value>,
    global_models: Option<Value>,
    cli_override: Option<CliOverride>,
    bin: String,
    bin_version: Option<String>,
    starts_session: bool,
    args: Vec<String>,
    decision: LaunchDecision,
    extra_flags: Vec<String>,
    parsed_rest: Vec<String>,
    session_name: Option<String>,
}

struct PickedPool {
    decision: IdentityDecision,
    pool_pick: Option<LaunchPoolDecision>,
    pool_ranking: Option<Vec<Candidate>>,
    last_ran_as: Option<LastRanAs>,
}

fn pick_from_pool(
    decided: IdentityDecision,
    params: &PrepareLaunchParams<'_>,
    parsed_argv: &ParsedLauncherArgv,
    read_only: bool,
    clean_env: &BTreeMap<String, String>,
) -> Result<PickedPool, LaunchError> {
    let Some(pool_name) = decided.pool.clone() else {
        return Ok(PickedPool {
            decision: decided,
            pool_pick: None,
            pool_ranking: None,
            last_ran_as: None,
        });
    };

    if let Some(member) = params.supervised.and_then(|s| s.member.as_ref()) {
        let mut next = decided.clone();
        next.name = Some(member.clone());
        return Ok(PickedPool {
            decision: next,
            pool_pick: Some(LaunchPoolDecision {
                name: pool_name.clone(),
                reasons: vec![
                    "resumed here by the supervising launcher after the previous member ran out of quota"
                        .to_owned(),
                ],
                provider: None,
                moved_off: None,
            }),
            pool_ranking: None,
            last_ran_as: None,
        });
    }

    let Some(farm) = params.farm else {
        let msg = format!(
            "agent-shim: pool \"{pool_name}\" was selected, but this launcher has no farm wired to read usage and pick a member with."
        );
        return Err(refuse(params.log, &msg, 1));
    };

    let empty_pools = BTreeMap::new();
    let pools = params.pools.unwrap_or(&empty_pools);
    let resume_tokens =
        resumed_context_tokens(farm.fs, &farm.claude_home, &farm.cwd, &parsed_argv.rest)
            .map_err(|fault| LaunchError::Io(fault.to_string()))?;
    let cli_profile = params
        .cli_flag_config_profile
        .or(parsed_argv.config_profile.as_deref());
    let provider_of = member_provider_resolver(
        params.fs,
        params.paths,
        clean_env,
        &farm.home,
        &farm.cwd,
        parsed_argv.provider.clone(),
        cli_profile,
        params.directory_rule_config_profile,
        params.global_default_config_profile,
    );

    let res = resolve_pool_launch(&ResolvePoolParams {
        pool_name: &pool_name,
        selected_via: decided.source.map_or("unknown", |s| s.as_str()),
        pools,
        paths: params.paths,
        fs: params.fs,
        cwd: &farm.cwd,
        now_ms: farm.now_ms,
        sleep_ms: farm.sleep_f64,
        passthrough: &parsed_argv.rest,
        resume_context_tokens: resume_tokens,
        committed_context_tokens: None,
        provider_of: Some(provider_of.as_ref()),
        wait: !read_only && parsed_argv.wait == Some(true),
        record_pick: !read_only,
        log: params.log,
    })
    .map_err(|err| reported(params.log, err))?;

    let mut next = decided;
    next.name = Some(res.identity);
    let now_ms = (farm.now_ms)();
    let last_ran_as = res.last_ran_as.map(|lr| {
        let ago_ms = agent_shim_core::iso_time::parse_iso_ms(&lr.at)
            .map_or(0.0, |ms| (now_ms - ms).max(0.0));
        LastRanAs {
            identity: lr.identity,
            ago_ms,
        }
    });
    Ok(PickedPool {
        decision: next,
        pool_pick: Some(LaunchPoolDecision {
            name: pool_name.clone(),
            reasons: res.reasons,
            provider: res.provider,
            moved_off: res.moved_off,
        }),
        pool_ranking: Some(res.candidates),
        last_ran_as,
    })
}

fn decide_launch(
    params: &PrepareLaunchParams<'_>,
    read_only: bool,
    removers: &Mutex<Vec<ReleaseFn>>,
) -> Result<DecidedLaunch, LaunchError> {
    let parsed_argv =
        parse_launcher_argv(params.argv).map_err(|e| LaunchError::Usage(e.to_string()))?;

    let argv_id = params.picked_identity.or(parsed_argv.identity.as_deref());
    let decided_identity = decide_from_disk(
        params.fs,
        params.paths,
        params.env,
        argv_id,
        params.directory_pinned_identity,
    )?;

    let config_dir_escape_hatch = decided_identity.config_dir_escape_hatch;
    let env = launch_environment(params.env, config_dir_escape_hatch);

    let cli_override = build_cli_override(&BuildCliOverrideParams {
        env: &env,
        provider_flag: None,
        category_flags: &parsed_argv.category_flags,
        share_flags: &parsed_argv.share_flags,
        hide_flags: &parsed_argv.hide_flags,
    })?;

    let picked = pick_from_pool(decided_identity, params, &parsed_argv, read_only, &env)?;
    let identity_decision = picked.decision;

    let default_lock_farm = RealFarmFs::new();
    let lock_token = next_token();
    let default_names_ports = real_identity_names_lock_ports(&default_lock_farm, &lock_token);
    let names_lock = if !read_only && !config_dir_escape_hatch && identity_decision.name.is_some() {
        let ports = params.names_lock.unwrap_or(&default_names_ports);
        Some((
            ports.fs,
            acquire_identity_names_lock(params.paths, ports)
                .map_err(|e| LaunchError::refused(e.to_string()))?,
        ))
    } else {
        None
    };
    struct LockGuard<'a>(
        Option<(
            &'a dyn FarmFs,
            agent_shim_core::launcher_core::lock::IdentityLockHandle,
        )>,
    );
    impl Drop for LockGuard<'_> {
        fn drop(&mut self) {
            if let Some((fs, handle)) = self.0.take() {
                // A lock left behind names a launcher that has gone, which the next operation takes over.
                let _ = handle.release(fs);
            }
        }
    }
    let _names_lock_guard = LockGuard(names_lock);

    let farm_identity = if !config_dir_escape_hatch && let Some(ref name) = identity_decision.name {
        identity_id_of(params.fs, params.paths, name)
            .map_err(|e| LaunchError::refused(e.to_string()))?
    } else {
        None
    };

    if !read_only
        && params.supervised.and_then(|s| s.member.as_ref()).is_none()
        && let (Some(fid), Some(name)) =
            (farm_identity.as_deref(), identity_decision.name.as_deref())
    {
        let target_dir = join_path(&params.paths.identities_dir, fid);
        warn_superseded_config_dir(
            params.log,
            params.fs,
            identity_decision.superseded_config_dir.as_deref(),
            name,
            &target_dir,
        );
    }

    if !read_only && let (Some(farm), Some(fid)) = (params.farm, farm_identity.as_deref()) {
        let rec_token = next_token();
        let lock = farm.lock_options(&rec_token);
        let classification = ClassificationPair {
            defaults: &farm.classification_defaults,
            overlay: farm.classification_overlay.as_ref(),
        };
        recover_farm_warning(
            &RecoverFarmParams {
                fs: farm.fs,
                identities_dir: &params.paths.identities_dir,
                identity: fid,
                now: farm.now_ms,
                lock,
                classification: Some(classification),
            },
            &mut |msg| params.log.warn(msg),
        )
        .map_err(|e| lock_refusal(params.log, e))?;
    }

    let loaded_identity = if let Some(ref name) = identity_decision.name {
        match read_identity(params.fs, params.paths, name, &is_time_zone) {
            Ok(Some(val)) => Some(val),
            Ok(None) => {
                let src = identity_decision.source.map_or("unknown", |s| s.as_str());
                let remedy = missing_identity_remedy(params.fs, params.paths, name)
                    .map_err(|error| LaunchError::refused(error.to_string()))?
                    .unwrap_or_else(|| format!("Run `agent-shim identity add {name}` first."));
                let msg = format!(
                    "agent-shim: no identity named \"{name}\" (selected via {src}). {remedy}"
                );
                return Err(refuse(params.log, &msg, 1));
            }
            Err(err) => return Err(LaunchError::refused(err.to_string())),
        }
    } else {
        None
    };

    if loaded_identity
        .as_ref()
        .and_then(|v| v.get("agent"))
        .and_then(Value::as_str)
        == Some("codex")
    {
        let n = identity_decision.name.as_deref().unwrap_or("");
        let msg =
            format!("Identity \"{n}\" belongs to Codex. Use agent-shim run --agent codex @{n}.");
        return Err(refuse(params.log, &msg, 1));
    }

    let identity_default_profile = loaded_identity
        .as_ref()
        .and_then(|v| v.get("defaultConfigProfile"))
        .and_then(Value::as_str);
    let config_profile_decision = decide_config_profile(&DecideConfigProfileParams {
        env: &env,
        cli_flag_config_profile: params
            .cli_flag_config_profile
            .or(parsed_argv.config_profile.as_deref()),
        directory_rule_config_profile: params.directory_rule_config_profile,
        identity_default_config_profile: identity_default_profile,
        global_default_config_profile: params.global_default_config_profile,
    });

    if let Some(ref pname) = config_profile_decision.name
        && !params.allow_missing_config_profile
    {
        match read_profile(params.fs, params.paths, pname) {
            Ok(Some(_)) => {}
            Ok(None) => {
                let msg = format!(
                    "agent-shim: no configuration profile named \"{pname}\" (selected via {}). Run `agent-shim profile add {pname}` first.",
                    config_profile_decision.source.as_str()
                );
                return Err(refuse(params.log, &msg, 1));
            }
            Err(err) => return Err(LaunchError::refused(err.to_string())),
        }
    }

    let home = params
        .farm
        .map_or_else(|| resolve_home_dir(&env), |f| f.home.clone());
    let cwd = params.farm.map_or_else(
        || {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".to_owned())
        },
        |f| f.cwd.clone(),
    );

    let (loaded_cascade, cascade_launch, cascade_models, cascade_diags, loaded_global_config) =
        if params.farm.is_some() {
            let lc = load_cascade(
                params.fs,
                params.paths,
                &home,
                &cwd,
                config_profile_decision.name.clone(),
                cli_override.clone(),
            )?;
            let ResolvedCascadeLayer {
                launch: l,
                models: m,
                diagnostics: d,
                global_config: g,
            } = resolve_cascade_layer(
                params.fs,
                params.paths,
                &home,
                &cwd,
                config_profile_decision.name.as_deref(),
                cli_override.clone(),
            )?;
            (Some(lc), l, m, d, g)
        } else {
            let g = read_cascade_file(
                params.fs,
                Path::new(&params.paths.global_config_file),
                &|value| parse_global_config(value, &is_time_zone),
            )
            .ok()
            .flatten()
            .map(|o| o.value);
            (None, None, None, Vec::new(), g)
        };

    let cli_provider = match parsed_argv.provider {
        Some(ProviderArg::Named(ref s)) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    };
    let identity_provider = loaded_identity
        .as_ref()
        .and_then(|v| v.get("provider"))
        .and_then(Value::as_str);

    let profile_err_for_provider: std::cell::RefCell<Option<String>> =
        std::cell::RefCell::new(None);
    let load_profile_cb = |name: &str| match load_profile_source(params.fs, params.paths, name) {
        Ok(src) => src,
        Err(err) => {
            let mut g = profile_err_for_provider.borrow_mut();
            if g.is_none() {
                *g = Some(err.to_string());
            }
            None
        }
    };
    let cascade_input = loaded_cascade
        .as_ref()
        .map(|lc| lc.as_cascade_input(&load_profile_cb));

    let provider_disabled = matches!(parsed_argv.provider, Some(ProviderArg::Disabled));
    let mut selected_provider: Option<SelectedProvider> = None;
    let mut resolved_provider_opt: Option<ResolvedProvider> = None;

    if !provider_disabled {
        let naming = ProviderNamingParams {
            fs: params.fs,
            paths: params.paths,
            cli_provider,
            cascade: cascade_input.as_ref(),
            identity_provider,
        };
        if read_only {
            selected_provider = select_provider(&naming).map_err(|e| reported(params.log, e))?;
        } else {
            if let Some(rp) = resolve_provider(&naming, &env, params.credentials)
                .map_err(|e| reported(params.log, e))?
            {
                for w in &rp.credential.warnings {
                    params.log.warn(w);
                }
                selected_provider = Some(SelectedProvider {
                    name: rp.name.clone(),
                    definition: rp.definition.clone(),
                });
                resolved_provider_opt = Some(rp);
            }
        }
    }

    if let Some(err) = profile_err_for_provider.into_inner() {
        return Err(LaunchError::refused(err));
    }

    let billing_now_ms = params.farm.map_or_else(now_epoch_ms, |f| (f.now_ms)());
    let mut billing_snapshot: Option<UsageSnapshot> = None;
    let mut billing_login: Option<AccountMetadata> = None;
    if params.farm.is_some()
        && let Some(ref fid) = farm_identity
    {
        match read_usage_snapshot(params.fs, Path::new(&params.paths.usage_snapshots_dir), fid) {
            Ok(snap_opt) => {
                let named_snap = match (snap_opt.as_ref(), identity_decision.name.as_ref()) {
                    (Some(s), Some(name)) => {
                        let mut cloned = s.clone();
                        cloned.identity = name.clone();
                        Some(cloned)
                    }
                    _ => snap_opt.clone(),
                };
                let target_prov = selected_provider
                    .as_ref()
                    .map_or(ANTHROPIC_PROVIDER, |p| p.name.as_str());
                for w in quota_warnings(named_snap.as_ref(), target_prov, billing_now_ms) {
                    params.log.warn(&w);
                }
                billing_snapshot = snap_opt;
            }
            Err(err) => {
                params.log.warn(&format!("agent-shim: {err}"));
            }
        }
        match read_account_metadata_strict(params.fs, Path::new(&params.paths.identities_dir), fid)
        {
            Ok(acct) => billing_login = acct,
            Err(err) => {
                params.log.warn(&format!("agent-shim: {err}"));
            }
        }
    }

    let identity_credential_block = if selected_provider.is_none() && farm_identity.is_some() {
        parse_credential_block_for(
            identity_decision.name.as_deref().unwrap_or("identity"),
            loaded_identity.as_ref().and_then(|v| v.get("credential")),
        )?
    } else {
        None
    };

    let identity_credential = if !read_only
        && let (Some(block), Some(fid), Some(iname)) = (
            identity_credential_block.as_ref(),
            farm_identity.as_deref(),
            identity_decision.name.as_deref(),
        ) {
        let Some(port) = params.credentials else {
            let msg = format!(
                "agent-shim: identity {iname} needs its credential resolved, but this launcher has no credential port wired"
            );
            return Err(refuse(params.log, &msg, 1));
        };
        let subject = format!("identity {iname}");
        let cache_key = identity_cache_key(fid);
        match resolve_credential(&ResolveCredentialParams {
            credential: block,
            env: &env,
            port,
            subject: &subject,
            cache_key: Some(&cache_key),
            refresh: false,
        }) {
            CredentialResolution::Resolved(cred) => {
                for w in &cred.warnings {
                    params.log.warn(w);
                }
                Some(cred)
            }
            CredentialResolution::Unavailable { message, .. } => {
                return Err(refuse(
                    params.log,
                    &format!("agent-shim: {message}"),
                    CREDENTIAL_UNAVAILABLE_EXIT,
                ));
            }
        }
    } else {
        None
    };

    let allow_ambient_env = parse_env_bool(
        "AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL",
        env.get("AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL")
            .map(String::as_str),
    )
    .map_err(LaunchError::Usage)?
        == Some(true);
    let allow_ambient_identity = loaded_identity
        .as_ref()
        .and_then(|v| v.get("allowAmbientCredential"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let injected_cred = identity_credential.as_ref().map(|ic| InjectedCredential {
        variable: target_var_name(ic.target).to_owned(),
        token: ic.token.clone(),
    });
    let guard_res = evaluate_ambient_credential_guard(
        &env,
        allow_ambient_identity,
        allow_ambient_env,
        identity_decision.name.as_deref(),
        selected_provider.is_some(),
        injected_cred.as_ref(),
    );
    if let agent_shim_core::check_report::AmbientCredentialGuardResult::Blocked {
        message, ..
    } = guard_res
    {
        if read_only && identity_credential_block.is_some() {
            params.log.warn(&format!(
                "{message} (not resolved here: the launch proceeds only if that value is the identity's own injected credential)"
            ));
        } else {
            return Err(refuse(params.log, &message, 1));
        }
    }

    if let Some(farm) = params.farm
        && (read_only || farm_identity.is_none())
    {
        let lines = diagnostic_lines(&cascade_diags);
        if !lines.is_empty() {
            print_diagnostic_lines(params.log, &lines, read_only);
        }
        let _ = farm;
    }

    let cascade_claude_version = cascade_launch
        .as_ref()
        .and_then(|l| l.get("claudeVersion"))
        .and_then(Value::as_str);
    let pinned_version = resolve_claude_version(
        parsed_argv.claude_version.as_deref(),
        &env,
        cascade_claude_version,
    )
    .map_err(|e| LaunchError::Usage(e.to_string()))?;

    let discovered =
        (params.resolve_claude_binary)(pinned_version.as_ref().map(|p| p.version.as_str()))?;

    let requested_flags = resolve_launch_flags(
        &agent_shim_core::launcher_core::flags::ResolveLaunchFlagsParams {
            cascade_launch: cascade_launch.as_ref(),
            flags: Some(&LaunchFlagOverrides {
                skip_permissions: parsed_argv.skip_permissions,
                remote_control: parsed_argv.remote_control,
                headroom: parsed_argv.headroom,
                track_usage: parsed_argv.track_usage,
                pause: parsed_argv.pause,
                explain: parsed_argv.explain,
                delay: parsed_argv.delay.clone(),
            }),
            env: &env,
        },
    )
    .map_err(LaunchError::Usage)?;

    let mut notes = Vec::new();
    let mut flags = requested_flags;
    if flags.remote_control
        && let (Some(prov), Some(fid), Some(iname)) = (
            selected_provider.as_ref(),
            farm_identity.as_deref(),
            identity_decision.name.as_deref(),
        )
    {
        let stored = params
            .has_stored_login
            .map(|f| f(fid))
            .transpose()
            .map_err(|fault| LaunchError::Io(fault.to_string()))?;
        let why = match stored {
            Some(false) => Some("has no stored login"),
            Some(true) => match params
                .has_usable_login
                .and_then(|f| f(fid, &discovered.path))
            {
                Some(false) => Some("has a stored login that is no longer usable"),
                _ => None,
            },
            None => None,
        };
        if let Some(reason) = why {
            notes.push(format!(
                "{iname} {reason}, so Remote Control is off; provider {} runs without it",
                prov.name
            ));
            flags.remote_control = false;
        }
    }

    let global_models = loaded_global_config
        .as_ref()
        .and_then(|g| g.get("models"))
        .cloned();
    let models = if loaded_cascade.is_some() && params.farm.is_some() {
        cascade_models
    } else {
        global_models.clone()
    };

    let extra_flags = split_extra_flags(env.get("CLAUDE_EXTRA_FLAGS").map(String::as_str));
    let mut check_settings_args = extra_flags.clone();
    check_settings_args.extend(parsed_argv.rest.iter().cloned());
    let caller_settings = has_settings_argument(&check_settings_args);
    let starts_session = !is_claude_subcommand(&parsed_argv.rest);
    let session_name = session_name_from_args(&parsed_argv.rest);

    let (args, _picker_suppressed) = build_args_for_supervisor(
        params.fs,
        params.paths,
        &env,
        &home,
        params.is_pid_alive,
        read_only,
        models.as_ref(),
        selected_provider.is_some(),
        params.supervised,
        caller_settings,
        starts_session,
        &flags,
        session_name.as_deref(),
        &extra_flags,
        &parsed_argv.rest,
        None,
    )?;

    let config_dir = if !config_dir_escape_hatch && let Some(ref fid) = farm_identity {
        Some(join_path(&params.paths.identities_dir, fid))
    } else {
        env.get("CLAUDE_CONFIG_DIR")
            .filter(|s| !s.is_empty())
            .cloned()
    };

    let decision = LaunchDecision {
        identity: identity_decision.name.clone(),
        identity_id: farm_identity.clone(),
        identity_source: identity_decision
            .source
            .map_or_else(|| "none".to_owned(), |s| s.as_str().to_owned()),
        pool: picked.pool_pick.clone(),
        config_dir_escape_hatch: identity_decision.config_dir_escape_hatch,
        config_dir,
        config_profile: config_profile_decision.name.clone(),
        config_profile_source: config_profile_decision.source.as_str().to_owned(),
        provider: selected_provider.as_ref().map(|p| p.name.clone()),
    };

    if !read_only && let (Some(farm), Some(fid)) = (params.farm, farm_identity.as_deref()) {
        let record_token = next_token();
        let record_path = register_launch(
            farm.fs,
            &params.paths.launches_dir,
            &LaunchRecordOwner {
                pid: farm.lock_options(&record_token).pid,
                identity: fid.to_owned(),
                started_at_ms: (farm.now_ms)(),
                token: record_token,
            },
            farm.is_running,
        )
        .map_err(|fault| LaunchError::Io(fault.to_string()))?;
        let path_owned = record_path;
        let remover: ReleaseFn = Box::new(move || {
            // A record left behind names a launcher that has gone, which the next launch removes.
            let _ = unregister_launch(&RealFarmFs::new(), &path_owned);
        });
        if let Ok(mut g) = removers.lock() {
            g.push(remover);
        }
    }

    let billing_provider = selected_provider.as_ref().map(|p| p.name.clone());
    Ok(DecidedLaunch {
        identity_decision,
        identity_label: loaded_identity
            .as_ref()
            .and_then(|v| v.get("label"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        pool_pick: picked.pool_pick,
        pool_ranking: picked.pool_ranking,
        last_ran_as: picked.last_ran_as,
        billing_login,
        billing_snapshot,
        billing_provider,
        billing_now_ms,
        config_dir_escape_hatch,
        env,
        farm_identity,
        config_profile_decision,
        provider: selected_provider,
        resolved_provider: resolved_provider_opt,
        identity_credential_block,
        identity_credential,
        pinned_version,
        notes,
        flags,
        models,
        global_models,
        cli_override,
        bin: discovered.path,
        bin_version: discovered.version,
        starts_session,
        args,
        decision,
        extra_flags,
        parsed_rest: parsed_argv.rest,
        session_name,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_args_for_supervisor(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
    is_pid_alive: &dyn Fn(u32) -> bool,
    read_only: bool,
    models: Option<&Value>,
    has_selected_provider: bool,
    supervised: Option<&SupervisedLaunch>,
    caller_settings: bool,
    starts_session: bool,
    flags: &ResolvedLaunchFlags,
    session_name: Option<&str>,
    extra_flags: &[String],
    rest: &[String],
    supervisor_pid_override: Option<u32>,
) -> Result<(Vec<String>, bool), LaunchError> {
    let door_fs: Arc<dyn agent_shim_door::state::DoorFs> = Arc::new(RealDoorFs);
    let listed = listed_provider_catalogues(
        fs,
        door_fs,
        paths,
        env,
        home,
        supervisor_pid_override,
        is_pid_alive,
        read_only,
    );
    let picker_settings = build_model_picker_settings(models, &listed, has_selected_provider);
    let supervised_settings = supervised.and_then(|s| s.settings.as_deref());
    let merged_opt = if caller_settings {
        merge_settings(&[supervised_settings])
    } else {
        merge_settings(&[supervised_settings, picker_settings.as_deref()])
    }
    .map_err(LaunchError::refused)?;
    let launcher_settings = supervised
        .and_then(|s| s.settings_file.clone())
        .or(merged_opt);

    if !starts_session {
        return Ok((rest.to_vec(), false));
    }

    let base_rest = match supervised {
        Some(sup) => with_supervision(rest, sup),
        None => rest.to_vec(),
    };
    let with_settings = with_launcher_settings(&base_rest, launcher_settings.as_deref());
    let flag_args = build_flag_args(flags.skip_permissions, flags.remote_control, session_name);
    let args = build_argv(&flag_args, extra_flags, &with_settings);
    Ok((args, picker_settings.is_some() && caller_settings))
}

/// Read-only launch resolution returning what a launch would pick without changing disk or starting daemons.
///
/// # Errors
///
/// Returns [`LaunchError`] if the launch would be refused.
pub fn resolve_launch(params: &PrepareLaunchParams<'_>) -> Result<LaunchResolution, LaunchError> {
    let dummy_removers = Mutex::new(Vec::new());
    let decided = decide_launch(params, true, &dummy_removers)?;
    let front_door =
        decided.provider.is_some() || decided.flags.headroom || decided.flags.track_usage;

    let front_door_ref = front_door.then_some(FrontDoorUpRef {
        port: 0,
        connect_port: 0,
        trust_bundle_path: "",
        session_token: "",
    });
    let headroom_ref = decided
        .flags
        .headroom
        .then_some(HeadroomUpRef { project_id: "" });
    let provider_ref = decided.provider.as_ref().map(|p| ResolvedProviderRef {
        name: &p.name,
        definition: &p.definition,
    });

    let built = build_env(&BuildEnvParams {
        base_env: &decided.env,
        config_dir_escape_hatch: decided.config_dir_escape_hatch,
        identity_id: decided.farm_identity.as_deref(),
        identities_dir: &params.paths.identities_dir,
        provider: provider_ref,
        identity_credential: None,
        frontdoor: front_door_ref,
        headroom: headroom_ref,
        session_id: "",
        remote_control: decided.flags.remote_control,
        tier_models: None,
        proxy_bypass: &decided.flags.proxy_bypass,
        statusline: decided.flags.statusline.as_ref(),
    });

    let mut env_names: BTreeSet<String> = built
        .iter()
        .filter(|(k, v)| {
            k.as_str() != agent_shim_core::check_report::INJECTED_ENV
                && decided.env.get(k.as_str()) != Some(*v)
        })
        .map(|(k, _)| k.clone())
        .collect();
    if let Some(ref block) = decided.identity_credential_block {
        let vars = credential_variables(block.target.unwrap_or(CredentialTarget::Bearer), "");
        for (name, val) in [
            ("ANTHROPIC_AUTH_TOKEN", vars.anthropic_auth_token),
            ("ANTHROPIC_API_KEY", vars.anthropic_api_key),
            ("CLAUDE_CODE_OAUTH_TOKEN", vars.claude_code_oauth_token),
        ] {
            if val.is_some() {
                env_names.insert(name.to_owned());
            }
        }
    }

    let credential_subject = if let Some(ref prov) = decided.provider {
        if is_router_provider(&prov.definition) {
            None
        } else {
            parse_credential_block(
                &prov
                    .definition
                    .get("credential")
                    .cloned()
                    .unwrap_or(Value::Null),
            )
            .map(|block| {
                (
                    "provider".to_owned(),
                    prov.name.clone(),
                    summarise_credential(&block),
                )
            })
        }
    } else if let (Some(block), Some(_fid), Some(iname)) = (
        decided.identity_credential_block.as_ref(),
        decided.farm_identity.as_ref(),
        decided.identity_decision.name.as_ref(),
    ) {
        Some((
            "identity".to_owned(),
            iname.clone(),
            summarise_credential(block),
        ))
    } else {
        None
    };

    let routing_headroom = decided.flags.headroom;
    Ok(LaunchResolution {
        decision: decided.decision,
        flags: decided.flags,
        claude_version: decided.pinned_version,
        bin: decided.bin,
        args: decided.args,
        credential_subject,
        routing_front_door: front_door,
        routing_headroom,
        environment: env_names.into_iter().collect(),
    })
}

/// Decides and prepares one complete Claude launch, atomically rolling back any recorded launches, daemon sessions, or probes if any step fails.
///
/// # Errors
///
/// Returns [`LaunchError`] if any check, credential resolution, resync, or daemon bring-up fails.
pub fn prepare_launch(params: &PrepareLaunchParams<'_>) -> Result<LaunchPlan, LaunchError> {
    let removers: Mutex<Vec<ReleaseFn>> = Mutex::new(Vec::new());
    let rollback = || {
        if let Ok(mut g) = removers.lock() {
            for r in g.drain(..) {
                r();
            }
        }
    };

    let result = prepare_launch_inner(params, &removers);
    if result.is_err() {
        rollback();
    }
    result
}

fn prepare_launch_inner(
    params: &PrepareLaunchParams<'_>,
    removers: &Mutex<Vec<ReleaseFn>>,
) -> Result<LaunchPlan, LaunchError> {
    let decided = decide_launch(params, false, removers)?;
    let env = &decided.env;

    let billing = params
        .farm
        .and(decided.farm_identity.as_ref())
        .map(|_| BillingFacts {
            login: decided.billing_login.as_ref(),
            snapshot: decided.billing_snapshot.as_ref(),
            provider: decided.billing_provider.as_deref(),
            now_ms: decided.billing_now_ms,
        });
    let profile_pair = decided
        .config_profile_decision
        .name
        .as_deref()
        .map(|n| (n, decided.config_profile_decision.source.as_str()));
    let prov_cred_desc = decided.resolved_provider.as_ref().map(|rp| {
        (
            rp.name.as_str(),
            format!(
                "{} from {}",
                rp.credential.target.as_str(),
                describe_source(&rp.credential.source)
            ),
        )
    });
    let id_cred_desc = decided.identity_credential.as_ref().map(|ic| {
        format!(
            "{} from {}",
            ic.target.as_str(),
            describe_source(&ic.source)
        )
    });

    let mut rows: Vec<ReportRow> =
        decision_rows(&agent_shim_core::launcher_core::report::DecisionFacts {
            identity: decided.identity_decision.name.as_deref(),
            identity_label: decided.identity_label.as_deref(),
            identity_source: decided
                .identity_decision
                .source
                .map_or("none", |s| s.as_str()),
            pool: decided.pool_pick.as_ref(),
            ranking: decided
                .flags
                .explain
                .then_some(decided.pool_ranking.as_deref())
                .flatten(),
            profile: profile_pair,
            provider: prov_cred_desc.as_ref().map(|(n, desc)| (*n, desc.as_str())),
            identity_credential: id_cred_desc.as_deref(),
            billing: billing.as_ref(),
            last_ran_as: decided.last_ran_as.as_ref(),
            limit_relaunch_from: params.supervised.and_then(|s| s.from.as_deref()),
        });

    let update_notice = params.update_hook.and_then(|hook| {
        let mode = params.update_mode.unwrap_or("off");
        (mode != "off").then(|| {
            let check_path = PathBuf::from(&params.paths.root).join("update.check");
            hook(mode, &check_path)
        })
    });

    let mut warnings: Vec<DiagnosticLine> = Vec::new();
    if let (Some(farm), Some(fid)) = (params.farm, decided.farm_identity.as_deref()) {
        let loaded_cascade = load_cascade(
            params.fs,
            params.paths,
            &farm.home,
            &farm.cwd,
            decided.config_profile_decision.name.clone(),
            decided.cli_override.clone(),
        )?;
        let load_profile = |name: &str| {
            load_profile_source(params.fs, params.paths, name)
                .ok()
                .flatten()
        };
        let cascade_input = loaded_cascade.as_cascade_input(&load_profile);
        let resync_token = next_token();
        let lock = farm.lock_options(&resync_token);
        let id_path = join_path(
            &join_path(&params.paths.identities_dir, fid),
            agent_shim_core::identity_records::IDENTITY_FILE,
        );
        let identity_exists = || {
            params
                .fs
                .stat_kind(Path::new(&id_path))
                .ok()
                .flatten()
                .is_some()
        };
        let res = resync_farm(&ResyncFarmParams {
            fs: farm.fs,
            identities_dir: &params.paths.identities_dir,
            identity: fid,
            config_profile: decided.config_profile_decision.name.as_deref(),
            claude_home: &farm.claude_home,
            home: &farm.home,
            cwd: &farm.cwd,
            env,
            branch: farm.branch.clone(),
            branch_detached: farm.branch_detached,
            cascade: &cascade_input,
            classification: ClassificationPair {
                defaults: &farm.classification_defaults,
                overlay: farm.classification_overlay.as_ref(),
            },
            now: farm.now_ms,
            unique_suffix: &farm.unique_suffix,
            identity_exists: Some(&identity_exists),
            lock,
        })
        .map_err(|err| match err {
            ResyncFarmError::Lock(e) => lock_refusal(params.log, e),
            ResyncFarmError::Fs(fault) => LaunchError::Io(fault.to_string()),
            ResyncFarmError::IdentityGone { message, .. } => refuse(params.log, &message, 1),
            ResyncFarmError::Settings(e) => {
                LaunchError::refused(format!("{}: {}", e.name(), e.message()))
            }
        })?;
        warnings = diagnostic_lines(&res.diagnostics);
        if !res.no_op {
            rows.push(farm_row(
                res.manifest.links.len(),
                res.manifest.materialised.len(),
                res.adopted.len(),
            ));
        }
    }

    if let Some(ref pv) = decided.pinned_version {
        rows.push(pinned_version_row(&pv.version, pv.source.as_str()));
    }

    if decided.models.is_some() {
        let default_targets = || {
            let h = resolve_home_dir(env);
            offered_target_refs(Arc::new(RealDoorFs), params.paths, env, &h)
        };
        let targets_cb: TargetsFn<'_> = params.provider_targets.unwrap_or(&default_targets);
        resolve_routed_provider_credentials(
            params.fs,
            params.paths,
            env,
            params.credentials,
            decided.models.as_ref(),
            targets_cb,
        )
        .map_err(|err| reported(params.log, err))?;
    }

    let reachability = if params.probe_reachability {
        decided
            .resolved_provider
            .as_ref()
            .and_then(|rp| start_provider_reachability(&rp.name, &rp.definition))
    } else {
        None
    };

    struct ReachabilityCancelGuard(Option<StartedProviderReachability>);
    impl Drop for ReachabilityCancelGuard {
        fn drop(&mut self) {
            if let Some(r) = self.0.take() {
                r.cancel();
            }
        }
    }
    let mut reach_guard = ReachabilityCancelGuard(reachability);

    let front_door_engaged =
        decided.resolved_provider.is_some() || decided.flags.headroom || decided.flags.track_usage;
    let session_id = params
        .supervised
        .map(|s| s.session_id.clone())
        .or_else(|| params.session_id_override.clone())
        .unwrap_or_else(random_uuid_v4);

    let home = params
        .farm
        .map_or_else(|| resolve_home_dir(env), |f| f.home.clone());
    let cwd = params.farm.map_or_else(
        || {
            std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".to_owned())
        },
        |f| f.cwd.clone(),
    );

    let resolved_models = decided.models.clone().or_else(|| {
        decided
            .global_models
            .as_ref()
            .map(|_| Value::Object(Map::new()))
    });
    let session_models = if resolved_models == decided.global_models {
        None
    } else {
        resolved_models
    };

    let config_dir = decided
        .decision
        .config_dir
        .clone()
        .unwrap_or_else(|| join_path(&home, ".claude"));

    struct PendingRelease(Option<ReleaseFn>);
    impl Drop for PendingRelease {
        fn drop(&mut self) {
            if let Some(rel) = self.0.take() {
                rel();
            }
        }
    }

    let mut front_door: Option<RealEnsuredFrontDoor> = None;
    if front_door_engaged {
        let Some(fd_port) = params.frontdoor else {
            let msg = "agent-shim: this launch routes through the front-door daemon, but this launcher has no front-door port wired; refusing to launch without it.";
            return Err(refuse(params.log, msg, 1));
        };
        let details = FrontDoorSessionDetails {
            session_id: session_id.clone(),
            identity: decided.farm_identity.clone(),
            models: session_models.clone(),
            config_dir: Some(config_dir.clone()),
            claude_version: decided.bin_version.clone(),
        };
        let (mut ensured, initial_fd_release) = fd_port
            .ensure(
                params.paths,
                env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
                Some(details.clone()),
            )
            .map_err(LaunchError::refused)?;
        let mut pending_fd = PendingRelease(Some(initial_fd_release));

        let mut before_pid = ensured.supervisor_pid;
        loop {
            if let Some(cat_warn) =
                fd_port.wait_for_catalogues(params.paths, before_pid, env, &home)
            {
                params.log.warn(&cat_warn);
            }
            let after_pid = read_front_door_state(
                &RealDoorFs,
                Path::new(&params.paths.frontdoor_state_file),
                false,
            )
            .ok()
            .flatten()
            .and_then(|s| s.supervisor_pid);
            if after_pid.is_none() || after_pid == Some(before_pid) {
                break;
            }
            let (next_ensured, next_release) = fd_port
                .ensure(
                    params.paths,
                    env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
                    Some(details.clone()),
                )
                .map_err(LaunchError::refused)?;
            ensured = next_ensured;
            pending_fd.0 = Some(next_release);
            if ensured.supervisor_pid == before_pid {
                break;
            }
            before_pid = ensured.supervisor_pid;
        }
        if let Some(fd_release) = pending_fd.0.take()
            && let Ok(mut g) = removers.lock()
        {
            g.push(fd_release);
        }
        if let Some(ref w) = ensured.trust_warning {
            params.log.warn(w);
        }
        front_door = Some(ensured);
    }

    let mut headroom_up: Option<HeadroomLaunchUp> = None;
    if decided.flags.headroom {
        let Some(hr_port) = params.headroom else {
            let msg = "agent-shim: headroom routing was requested but this launcher has no headroom port wired; refusing to launch without it.";
            return Err(refuse(params.log, msg, 1));
        };
        let (hr, hr_release) = hr_port
            .ensure(params.paths, &cwd, decided.resolved_provider.is_some())
            .map_err(LaunchError::refused)?;
        if let Ok(mut g) = removers.lock() {
            g.push(hr_release);
        }
        headroom_up = Some(hr);
    }

    rows.extend(routing_rows(&RoutingFacts {
        front_door: front_door.as_ref().map(|fd| (fd.port, fd.connect_port)),
        headroom_project_id: headroom_up.as_ref().map(|h| h.project_id.clone()),
        provider: decided.resolved_provider.is_some(),
    }));

    let mut tier_models_map = BTreeMap::new();
    if let Some(tiers) = decided
        .models
        .as_ref()
        .and_then(|m| m.get("tiers"))
        .and_then(Value::as_object)
    {
        for (k, v) in tiers {
            if let Some(s) = v.as_str() {
                tier_models_map.insert(k.clone(), s.to_owned());
            }
        }
    }

    let final_env = build_env(&BuildEnvParams {
        base_env: env,
        config_dir_escape_hatch: decided.config_dir_escape_hatch,
        identity_id: decided.farm_identity.as_deref(),
        identities_dir: &params.paths.identities_dir,
        provider: decided
            .resolved_provider
            .as_ref()
            .map(|rp| ResolvedProviderRef {
                name: &rp.name,
                definition: &rp.definition,
            }),
        identity_credential: decided
            .identity_credential
            .as_ref()
            .map(|ic| IdentityCredentialRef {
                target: ic.target,
                token: &ic.token,
            }),
        frontdoor: front_door.as_ref().map(|fd| FrontDoorUpRef {
            port: fd.port,
            connect_port: fd.connect_port,
            trust_bundle_path: &fd.trust_bundle_path,
            session_token: &fd.session_token,
        }),
        headroom: headroom_up.as_ref().map(|hr| HeadroomUpRef {
            project_id: &hr.project_id,
        }),
        session_id: &session_id,
        remote_control: decided.flags.remote_control,
        tier_models: (!tier_models_map.is_empty()).then_some(&tier_models_map),
        proxy_bypass: &decided.flags.proxy_bypass,
        statusline: decided.flags.statusline.as_ref(),
    });

    let home = params
        .farm
        .map_or_else(|| resolve_home_dir(env), |f| f.home.clone());
    let check_settings_args = {
        let mut v = decided.extra_flags.clone();
        v.extend(decided.parsed_rest.iter().cloned());
        v
    };
    let caller_settings = has_settings_argument(&check_settings_args);
    let (mut launch_args, picker_suppressed) = build_args_for_supervisor(
        params.fs,
        params.paths,
        env,
        &home,
        params.is_pid_alive,
        false,
        decided.models.as_ref(),
        decided.provider.is_some(),
        params.supervised,
        caller_settings,
        decided.starts_session,
        &decided.flags,
        decided.session_name.as_deref(),
        &decided.extra_flags,
        &decided.parsed_rest,
        front_door.as_ref().map(|fd| fd.supervisor_pid),
    )?;

    if let Some(hook) = params.stage_control_plugin
        && let Some(staged) = hook(
            &launch_args,
            decided.bin_version.as_deref(),
            decided.starts_session,
            params.supervised.is_some(),
            &|msg| params.log.warn(msg),
        )
    {
        launch_args = (staged.args_for)(&launch_args);
        if let Ok(mut g) = removers.lock() {
            g.push(staged.release);
        }
    }

    if picker_suppressed {
        rows.push(note_row(
            "--settings was passed, so /model keeps Claude Code's own model names",
        ));
    }
    for n in &decided.notes {
        rows.push(note_row(n));
    }

    let unreachable = reach_guard.0.take().and_then(|r| r.line());
    params.log.report(&rows);
    if let Some(msg) = unreachable {
        params.log.warn(&msg);
    }
    print_diagnostic_lines(params.log, &warnings, false);

    let mut plan_releases = Vec::new();
    if let Ok(mut g) = removers.lock() {
        plan_releases.extend(g.drain(..));
    }

    let delay_ms = decided.flags.delay_ms;
    let pause = decided.flags.pause;
    let hold_fn: Box<dyn FnOnce() -> HoldOutcome + Send> = match params.hold.as_ref() {
        Some(hold_port) => {
            let hold_port = Arc::clone(hold_port);
            let hold_cfg = LaunchHold { delay_ms, pause };
            Box::new(move || {
                hold_before_launch(&hold_cfg, Some(hold_port.as_ref()), &mut |message| {
                    StdioLogPort::detect().info(message);
                })
            })
        }
        None => Box::new(|| HoldOutcome::Go),
    };

    let mark_started_fn = update_notice.map(|n| n.mark_child_started);

    Ok(LaunchPlan {
        bin: decided.bin,
        args: launch_args,
        env: final_env,
        session_id,
        decision: decided.decision,
        hold_fn: Mutex::new(Some(hold_fn)),
        mark_started_fn: Mutex::new(mark_started_fn),
        releases: Mutex::new(plan_releases),
        released: AtomicBool::new(false),
    })
}

/// Runs a [`LaunchPlan`] against `spawn`, releasing registrations regardless of outcome.
///
/// # Errors
///
/// Returns [`LaunchError`] if spawning fails.
pub fn run_launch_plan(plan: LaunchPlan, spawn: &dyn SpawnChildPort) -> Result<i32, LaunchError> {
    let (plan, hold_outcome) = plan.hold();
    if hold_outcome == HoldOutcome::Cancelled {
        plan.release();
        return Ok(LAUNCH_CANCELLED_EXIT);
    }
    plan.mark_child_started();
    let res = spawn.spawn_inherit(&plan.bin, &plan.args, &plan.env);
    plan.release();
    res
}

/// Inputs to [`with_identity_claude`].
pub struct WithIdentityClaudeParams<'a> {
    pub paths: &'a LayoutPaths,
    pub cwd: &'a str,
    pub env: &'a BTreeMap<String, String>,
    pub home: &'a str,
    pub timeout: Duration,
}

/// Prepared headless `claude` handle passed to `use_fn`.
pub struct IdentityClaudeRun {
    pub launch: ClaudePrintLaunch,
    pub abort: AbortSignal,
}

/// Plans a headless launch for `identity` (`@<identity> --no-provider <flags...>`), runs async `use_fn` under `timeout`, and guarantees plan release.
///
/// # Errors
///
/// Returns a human-readable refusal or operation error string.
pub async fn with_identity_claude<T, F, Fut>(
    params: &WithIdentityClaudeParams<'_>,
    identity: &str,
    flags: &[String],
    use_fn: F,
) -> Result<T, String>
where
    F: FnOnce(IdentityClaudeRun) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut argv = vec![format!("@{identity}"), "--no-provider".to_owned()];
    argv.extend(flags.iter().cloned());

    let paths_owned = params.paths.clone();
    let env_owned = params.env.clone();
    let home_owned = params.home.to_owned();
    let cwd_owned = params.cwd.to_owned();

    let plan = tokio::task::spawn_blocking(move || {
        let fs = RealConfigFs;
        let farm_fs = RealFarmFs::new();
        let run = RealRunPort;
        let log = RecordingLogPort::new();
        let (class_defaults, class_overlay) =
            load_classification(&fs, &paths_owned).map_err(|e| e.to_string())?;
        let loaded = load_cascade(&fs, &paths_owned, &home_owned, &cwd_owned, None, None)
            .map_err(|e| e.to_string())?;
        let selections = read_directory_selections(&loaded.levels);
        let global_default_profile = loaded
            .global_config
            .as_ref()
            .and_then(|g| g.get("defaultConfigProfile"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let pools =
            parse_pool_definitions(loaded.global_config.as_ref().and_then(|g| g.get("pools")));
        let git = resolve_git_branch(&run, &cwd_owned);
        let farm = FarmRuntime {
            fs: &farm_fs,
            claude_home: resolve_claude_home(&env_owned, &home_owned),
            home: home_owned.clone(),
            cwd: cwd_owned.clone(),
            branch: git.branch,
            branch_detached: git.detached,
            classification_defaults: class_defaults,
            classification_overlay: class_overlay,
            now_ms: &now_epoch_ms,
            unique_suffix: format!("{}.{}", std::process::id(), random_uuid_v4()),
            pid: std::process::id(),
            is_running: &real_is_process_running,
            sleep_u64: &sleep_sync_u64,
            sleep_f64: &sleep_sync,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: Some(1),
        };
        let lock_tok = next_token();
        let names_lock = non_waiting_identity_names_lock_ports(&farm_fs, &lock_tok);
        let creds = RealCredentialPort::with_cache(paths_owned.clone(), &home_owned);
        let fd_port = RealFrontDoorLaunchPort;
        let hr_port = RealHeadroomLaunchPort;
        let is_alive = real_is_process_alive;
        let resolve_bin = |pinned: Option<&str>| {
            resolve_real_claude_binary(&paths_owned, &env_owned, None, pinned)
                .map_err(|e| LaunchError::refused(e.to_string()))
        };
        prepare_launch(&PrepareLaunchParams {
            paths: &paths_owned,
            fs: &fs,
            env: &env_owned,
            argv: &argv,
            is_pid_alive: &is_alive,
            log: &log,
            resolve_claude_binary: &resolve_bin,
            picked_identity: None,
            directory_pinned_identity: selections.identity.as_deref(),
            directory_rule_config_profile: selections.config_profile.as_deref(),
            cli_flag_config_profile: None,
            global_default_config_profile: global_default_profile.as_deref(),
            pools: (!pools.is_empty()).then_some(&pools),
            farm: Some(&farm),
            names_lock: Some(&names_lock),
            frontdoor: Some(&fd_port),
            headroom: Some(&hr_port),
            credentials: Some(&creds),
            probe_reachability: false,
            allow_missing_config_profile: false,
            update_mode: Some("off"),
            update_hook: None,
            supervised: None,
            hold: None,
            has_stored_login: Some(&|fid| {
                let farm_root = join_path(&paths_owned.identities_dir, fid);
                identity_sign_in(&farm_fs, &run, &farm_root, false, None).map(|answer| {
                    answer.state != agent_shim_core::check_report::SignInState::SignedOut
                })
            }),
            has_usable_login: Some(&|fid, claude_bin| {
                let config_dir = join_path(&paths_owned.identities_dir, fid);
                stored_login_usable(&run, claude_bin, &config_dir, &env_owned)
            }),
            stage_control_plugin: None,
            provider_targets: None,
            session_id_override: None,
        })
        .map_err(|err| {
            let errs = log.errors();
            if errs.is_empty() {
                err.to_string()
            } else {
                errs.join("\n")
            }
        })
    })
    .await
    .map_err(|e| format!("launcher setup task panicked: {e}"))??;

    let (abort_handle, abort_signal) = AbortHandle::new();
    let timer_handle = abort_handle;
    let timeout = params.timeout;
    let timer = tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        timer_handle.abort();
    });

    let launch = ClaudePrintLaunch {
        bin: PathBuf::from(&plan.bin),
        cwd: PathBuf::from(params.cwd),
        env: plan.env.clone(),
    };
    let res = use_fn(IdentityClaudeRun {
        launch,
        abort: abort_signal,
    })
    .await;
    timer.abort();
    plan.release();
    res
}

/// Optional options controlling [`run_claude`] CLI orchestration.
#[derive(Default)]
pub struct RunClaudeOptions {
    pub supervise_hook: Option<SuperviseHook>,
    pub stage_control_plugin: Option<StageControlPluginHook>,
    pub update_hook: Option<UpdateCheckHook>,
}

/// Complete terminal Claude launch pipeline.
///
/// # Errors
///
/// Returns [`LaunchError`] carrying the exact exit code for usage, cancel, refusal, or I/O errors.
pub async fn run_claude(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    argv: &[String],
    options: &RunClaudeOptions,
) -> Result<i32, LaunchError> {
    let env = env.clone();
    refuse_launch_loop(&env, current_ppid())?;

    let home = resolve_home_dir(&env);
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());

    let parsed_native = parse_launcher_argv(argv).map_err(|e| LaunchError::Usage(e.to_string()))?;
    if parsed_native.native {
        let resolve_bin = |pinned: Option<&str>| {
            resolve_real_claude_binary(paths, &env, None, pinned)
                .map_err(|e| LaunchError::refused(e.to_string()))
        };
        return run_native_launch(&parsed_native, &env, &resolve_bin, &RealSpawnChildPort);
    }

    let fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let run = RealRunPort;
    let log = StdioLogPort::detect();
    let (class_defaults, class_overlay) = load_classification(&fs, paths)?;
    let loaded = load_cascade(&fs, paths, &home, &cwd, None, None)?;
    let selections = read_directory_selections(&loaded.levels);
    let global_default_profile = loaded
        .global_config
        .as_ref()
        .and_then(|g| g.get("defaultConfigProfile"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let pools = parse_pool_definitions(loaded.global_config.as_ref().and_then(|g| g.get("pools")));
    let update_mode = loaded
        .global_config
        .as_ref()
        .and_then(|g| g.get("update"))
        .and_then(|u| u.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_owned();

    let git = resolve_git_branch(&run, &cwd);
    let farm = FarmRuntime {
        fs: &farm_fs,
        claude_home: resolve_claude_home(&env, &home),
        home: home.clone(),
        cwd: cwd.clone(),
        branch: git.branch,
        branch_detached: git.detached,
        classification_defaults: class_defaults.clone(),
        classification_overlay: class_overlay.clone(),
        now_ms: &now_epoch_ms,
        unique_suffix: format!("{}.{}", std::process::id(), random_uuid_v4()),
        pid: std::process::id(),
        is_running: &real_is_process_running,
        sleep_u64: &sleep_sync_u64,
        sleep_f64: &sleep_sync,
        stale_after_ms: None,
        retry_delay_ms: None,
        max_attempts: None,
    };

    #[cfg(unix)]
    let (stdin_tty, stdout_tty) = (
        agent_shim_os::tty::isatty_stdin(),
        agent_shim_os::tty::isatty_stdout(),
    );
    #[cfg(windows)]
    let (stdin_tty, stdout_tty) = (
        agent_shim_win::console::is_console_stdin(),
        agent_shim_win::console::is_console_stdout(),
    );
    let interactive = stdin_tty && stdout_tty;

    let prompts = TtyPrompts;
    let initial_decision = decide_from_disk(
        &fs,
        paths,
        &env,
        parsed_native.identity.as_deref(),
        selections.identity.as_deref(),
    )?;

    let mut allow_missing_config_profile = false;
    if stdin_tty {
        if let Some(ref name) = initial_decision.name {
            let rec_tok = next_token();
            let lock = farm.lock_options(&rec_tok);
            let ok = ready_terminal_identity(
                paths,
                &fs,
                &farm_fs,
                name,
                &now_epoch_ms,
                &lock,
                &class_defaults,
                class_overlay.as_ref(),
                &mut |w| log.warn(w),
                &mut |missing_name| {
                    let kc = RealKeychainLoginCheck;
                    run_identity_wizard(&prompts, &fs, paths, missing_name, &kc, false)
                },
            )?;
            if !ok {
                return Err(LaunchError::PromptCancelled);
            }
        }
        let loaded_id = match initial_decision.name.as_deref() {
            Some(name) => read_identity(&fs, paths, name, &is_time_zone)
                .map_err(|error| LaunchError::refused(error.to_string()))?,
            None => None,
        };
        let id_default_prof = loaded_id
            .as_ref()
            .and_then(|v| v.get("defaultConfigProfile"))
            .and_then(Value::as_str);
        let prof_decision = decide_config_profile(&DecideConfigProfileParams {
            env: &env,
            cli_flag_config_profile: parsed_native.config_profile.as_deref(),
            directory_rule_config_profile: selections.config_profile.as_deref(),
            identity_default_config_profile: id_default_prof,
            global_default_config_profile: global_default_profile.as_deref(),
        });
        if let Some(ref pname) = prof_decision.name
            && matches!(read_profile(&fs, paths, pname), Ok(None))
        {
            let choice = prompts
                .select(&SelectParams {
                    message: format!(
                        "Configuration profile \"{pname}\" was selected for this launch (via {}) but doesn't exist yet. Create it now?",
                        prof_decision.source.as_str()
                    ),
                    options: vec![
                        PromptOption::new("create", "Create it and choose categories"),
                        PromptOption::new("skip", "Launch without it"),
                    ],
                    initial_value: None,
                })
                .map_err(|e| LaunchError::Io(e.to_string()))?;
            let Some(chosen) = choice.into_option() else {
                return Err(LaunchError::PromptCancelled);
            };
            if chosen == "create" {
                if run_profile_wizard(
                    &prompts,
                    &fs,
                    paths,
                    ProfileWizardMode::Create(pname.clone()),
                )?
                .is_none()
                {
                    return Err(LaunchError::PromptCancelled);
                }
            } else {
                allow_missing_config_profile = true;
            }
        }
    }

    if initial_decision.pool.is_some() {
        let log_warn = Arc::new(|line: &str| {
            let stdio = StdioLogPort::detect();
            stdio.warn(line);
        });
        refresh_launch_pool_usage(paths, argv, &env, &home, &cwd, log_warn)
            .await
            .map_err(|error| LaunchError::Store(error.to_string()))?;
    }

    let id_names = valid_identity_names(&fs, paths);
    let provider_of_picker = member_provider_resolver(
        &fs,
        paths,
        &env,
        &home,
        &cwd,
        parsed_native.provider.clone(),
        parsed_native.config_profile.as_deref(),
        selections.config_profile.as_deref(),
        global_default_profile.as_deref(),
    );
    let picked = run_identity_picker(&RunIdentityPickerParams {
        parsed: &parsed_native,
        decision: &initial_decision,
        interactive,
        paths,
        fs: &fs,
        pools: &pools,
        cwd: &cwd,
        now_ms: &now_epoch_ms,
        identity_names: &id_names,
        provider_of: Some(provider_of_picker.as_ref()),
        prompts: &prompts,
    })?;
    let picked_identity = match picked {
        PickerOutcome::Cancelled => return Err(LaunchError::IdentityPickerCancelled),
        PickerOutcome::Selected { selector } => Some(selector),
        PickerOutcome::Unchanged => None,
    };

    let launch_decision = match picked_identity.as_deref() {
        None => initial_decision.clone(),
        Some(sel) => decide_identity(&DecideIdentityParams {
            env: &env,
            argv0_identity: Some(sel),
            directory_pinned_identity: None,
            read_active_identity_file: &|| None,
        })
        .map_err(|e| LaunchError::refused(e.to_string()))?,
    };
    if launch_decision.pool != initial_decision.pool && launch_decision.pool.is_some() {
        let log_warn = Arc::new(|line: &str| {
            let stdio = StdioLogPort::detect();
            stdio.warn(line);
        });
        refresh_launch_pool_usage(paths, argv, &env, &home, &cwd, log_warn)
            .await
            .map_err(|error| LaunchError::Store(error.to_string()))?;
    }
    let env = environment_after_probes(&env);

    let default_update_hook = crate::update::launch_hook::real_update_check_hook(
        paths.clone(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    let effective_update_hook = options.update_hook.as_ref().unwrap_or(&default_update_hook);

    if let Some(pool_name) = launch_decision.pool.as_deref() {
        if let Some(sup_hook) = options.supervise_hook.as_ref() {
            if let Some(code) = sup_hook(pool_name, &pools, &parsed_native.rest) {
                return Ok(code);
            }
        } else {
            let policy = crate::supervise::launch::parse_supervise_pool_policy(
                loaded.global_config.as_ref().and_then(|g| g.get("pools")),
                pool_name,
            );
            if crate::supervise::launch::supervises_launch(policy.as_ref(), &parsed_native.rest) {
                let extra_flags =
                    split_extra_flags(env.get("CLAUDE_EXTRA_FLAGS").map(String::as_str));
                let prepare_cb = build_supervise_prepare_fn(
                    paths,
                    &env,
                    argv,
                    &farm,
                    &selections,
                    picked_identity.as_deref(),
                    global_default_profile.as_deref(),
                    &pools,
                    allow_missing_config_profile,
                    &update_mode,
                    Some(effective_update_hook),
                );
                if let Some(code) = crate::supervise::launch::run_supervised(
                    &crate::supervise::launch::RunSupervisedParams {
                        paths,
                        pool: pool_name,
                        pools: &pools,
                        policy,
                        claude_home: &farm.claude_home,
                        home: &home,
                        cwd: &cwd,
                        env: &env,
                        passthrough: &parsed_native.rest,
                        extra_flags: &extra_flags,
                        prepare: prepare_cb,
                        log: &log,
                        stdin_tty,
                        stdout_tty,
                    },
                )
                .await?
                {
                    return Ok(code);
                }
            }
        }
    }

    let lock_tok = next_token();
    let names_lock = real_identity_names_lock_ports(&farm_fs, &lock_tok);
    let creds = RealCredentialPort::with_cache(paths.clone(), &home);
    let fd_port = RealFrontDoorLaunchPort;
    let hr_port = RealHeadroomLaunchPort;
    let hold_port: Arc<dyn HoldPort + Send + Sync> = Arc::new(RealHoldPort);
    let is_alive = real_is_process_alive;
    let resolve_bin = |pinned: Option<&str>| {
        resolve_real_claude_binary(paths, &env, None, pinned)
            .map_err(|e| LaunchError::refused(e.to_string()))
    };
    let default_control_plugin = crate::supervise::control::real_stage_control_plugin_hook(paths);
    let stage_control_plugin = options
        .stage_control_plugin
        .as_ref()
        .unwrap_or(&default_control_plugin);
    let plan = prepare_launch(&PrepareLaunchParams {
        paths,
        fs: &fs,
        env: &env,
        argv,
        is_pid_alive: &is_alive,
        log: &log,
        resolve_claude_binary: &resolve_bin,
        picked_identity: picked_identity.as_deref(),
        directory_pinned_identity: selections.identity.as_deref(),
        directory_rule_config_profile: selections.config_profile.as_deref(),
        cli_flag_config_profile: None,
        global_default_config_profile: global_default_profile.as_deref(),
        pools: (!pools.is_empty()).then_some(&pools),
        farm: Some(&farm),
        names_lock: Some(&names_lock),
        frontdoor: Some(&fd_port),
        headroom: Some(&hr_port),
        credentials: Some(&creds),
        probe_reachability: true,
        allow_missing_config_profile,
        update_mode: Some(&update_mode),
        update_hook: Some(effective_update_hook),
        supervised: None,
        hold: Some(hold_port),
        has_stored_login: Some(&|fid| {
            let farm_root = join_path(&paths.identities_dir, fid);
            identity_sign_in(&farm_fs, &run, &farm_root, false, None)
                .map(|answer| answer.state != agent_shim_core::check_report::SignInState::SignedOut)
        }),
        has_usable_login: Some(&|fid, claude_bin| {
            let config_dir = join_path(&paths.identities_dir, fid);
            stored_login_usable(&run, claude_bin, &config_dir, &env)
        }),
        stage_control_plugin: Some(stage_control_plugin),
        provider_targets: None,
        session_id_override: None,
    })?;
    run_launch_plan(plan, &RealSpawnChildPort)
}

/// What a launch from `cwd` with `argv` and `env` would resolve to, and the warnings resolving it raised, changing nothing. `host_env` is the environment of the process asking, which says where the home and Claude directories are.
///
/// # Errors
///
/// Returns [`LaunchError::Refused`] with the launcher's own words when the launch would be refused, and any other [`LaunchError`] for a fault.
pub fn resolve_launch_at(
    paths: &LayoutPaths,
    host_env: &BTreeMap<String, String>,
    cwd: &str,
    env: &BTreeMap<String, String>,
    argv: &[String],
) -> Result<(LaunchResolution, Vec<String>), LaunchError> {
    let home = resolve_home_dir(host_env);
    let fs = RealConfigFs;
    let farm_fs = RealFarmFs::new();
    let run = RealRunPort;
    let log = RecordingLogPort::new();
    let (class_defaults, class_overlay) = load_classification(&fs, paths)?;
    let loaded = load_cascade(&fs, paths, &home, cwd, None, None)?;
    let selections = read_directory_selections(&loaded.levels);
    let global = |key: &str| loaded.global_config.as_ref().and_then(|g| g.get(key));
    let global_default_profile = global("defaultConfigProfile")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let pools = parse_pool_definitions(global("pools"));
    let update_mode = global("update")
        .and_then(|update| update.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off")
        .to_owned();
    let git = resolve_git_branch(&run, cwd);
    let farm = FarmRuntime {
        fs: &farm_fs,
        claude_home: resolve_claude_home(host_env, &home),
        home: home.clone(),
        cwd: cwd.to_owned(),
        branch: git.branch,
        branch_detached: git.detached,
        classification_defaults: class_defaults,
        classification_overlay: class_overlay,
        now_ms: &now_epoch_ms,
        unique_suffix: format!("{}.{}", std::process::id(), random_uuid_v4()),
        pid: std::process::id(),
        is_running: &real_is_process_running,
        sleep_u64: &sleep_sync_u64,
        sleep_f64: &sleep_sync,
        stale_after_ms: None,
        retry_delay_ms: None,
        max_attempts: None,
    };
    let lock_tok = next_token();
    let names_lock = real_identity_names_lock_ports(&farm_fs, &lock_tok);
    let creds = RealCredentialPort::with_cache(paths.clone(), &home);
    let fd_port = RealFrontDoorLaunchPort;
    let hr_port = RealHeadroomLaunchPort;
    let is_alive = real_is_process_alive;
    let resolve_bin = |pinned: Option<&str>| {
        resolve_real_claude_binary(paths, host_env, None, pinned)
            .map_err(|e| LaunchError::refused(e.to_string()))
    };
    let resolved = resolve_launch(&PrepareLaunchParams {
        paths,
        fs: &fs,
        env,
        argv,
        is_pid_alive: &is_alive,
        log: &log,
        resolve_claude_binary: &resolve_bin,
        picked_identity: None,
        directory_pinned_identity: selections.identity.as_deref(),
        directory_rule_config_profile: selections.config_profile.as_deref(),
        cli_flag_config_profile: None,
        global_default_config_profile: global_default_profile.as_deref(),
        pools: (!pools.is_empty()).then_some(&pools),
        farm: Some(&farm),
        names_lock: Some(&names_lock),
        frontdoor: Some(&fd_port),
        headroom: Some(&hr_port),
        credentials: Some(&creds),
        probe_reachability: true,
        allow_missing_config_profile: false,
        update_mode: Some(&update_mode),
        update_hook: None,
        supervised: None,
        hold: None,
        has_stored_login: Some(&|fid| {
            let farm_root = join_path(&paths.identities_dir, fid);
            identity_sign_in(&farm_fs, &run, &farm_root, false, None)
                .map(|answer| answer.state != agent_shim_core::check_report::SignInState::SignedOut)
        }),
        has_usable_login: Some(&|fid, claude_bin| {
            let config_dir = join_path(&paths.identities_dir, fid);
            stored_login_usable(&run, claude_bin, &config_dir, env)
        }),
        stage_control_plugin: None,
        provider_targets: None,
        session_id_override: None,
    });
    match resolved {
        Ok(resolution) => Ok((resolution, log.warnings())),
        Err(LaunchError::Reported { exit_code }) => {
            let said = log.errors().join("\n");
            Err(LaunchError::Refused {
                message: if said.is_empty() {
                    format!("the launch was refused (exit {exit_code})")
                } else {
                    said
                },
                exit_code,
            })
        }
        Err(other) => Err(other),
    }
}

impl LaunchResolution {
    /// The resolution and its warnings as the typed API answers them, members in the order of its output schema.
    #[must_use]
    pub fn to_json(&self, warnings: &[String]) -> Value {
        fn put(object: &mut Map<String, Value>, key: &str, value: Option<Value>) {
            if let Some(value) = value {
                object.insert(key.to_owned(), value);
            }
        }
        let text = |value: &Option<String>| value.clone().map(Value::String);
        let decision = &self.decision;
        let mut decided = Map::new();
        put(&mut decided, "identity", text(&decision.identity));
        put(&mut decided, "identityId", text(&decision.identity_id));
        decided.insert("identitySource".to_owned(), json!(decision.identity_source));
        let pool = decision.pool.as_ref().map(|pool| {
            let mut picked = Map::new();
            picked.insert("name".to_owned(), json!(pool.name));
            picked.insert("reasons".to_owned(), json!(pool.reasons));
            put(&mut picked, "provider", text(&pool.provider));
            let moved = pool
                .moved_off
                .as_ref()
                .map(|moved| json!({ "identity": moved.identity, "reason": moved.reason }));
            put(&mut picked, "movedOff", moved);
            Value::Object(picked)
        });
        put(&mut decided, "pool", pool);
        decided.insert(
            "configDirEscapeHatch".to_owned(),
            json!(decision.config_dir_escape_hatch),
        );
        put(&mut decided, "configDir", text(&decision.config_dir));
        put(
            &mut decided,
            "configProfile",
            text(&decision.config_profile),
        );
        decided.insert(
            "configProfileSource".to_owned(),
            json!(decision.config_profile_source),
        );
        put(&mut decided, "provider", text(&decision.provider));

        let flags = &self.flags;
        let mut chosen = Map::new();
        for (key, value) in [
            ("skipPermissions", json!(flags.skip_permissions)),
            ("remoteControl", json!(flags.remote_control)),
            ("headroom", json!(flags.headroom)),
            ("trackUsage", json!(flags.track_usage)),
            ("pause", json!(flags.pause)),
            ("explain", json!(flags.explain)),
            ("delayMs", json!(flags.delay_ms)),
            ("proxyBypass", json!(flags.proxy_bypass)),
        ] {
            chosen.insert(key.to_owned(), value);
        }
        put(&mut chosen, "statusline", flags.statusline.clone());

        let mut answer = Map::new();
        answer.insert("decision".to_owned(), Value::Object(decided));
        answer.insert("flags".to_owned(), Value::Object(chosen));
        let version = self
            .claude_version
            .as_ref()
            .map(|pinned| json!({ "version": pinned.version, "source": pinned.source.as_str() }));
        put(&mut answer, "claudeVersion", version);
        answer.insert("bin".to_owned(), json!(self.bin));
        answer.insert("args".to_owned(), json!(self.args));
        let credential = self.credential_subject.as_ref().map(|(subject, name, summary)| {
            json!({ "subject": subject, "name": name, "summary": summary.to_json() })
        });
        put(&mut answer, "credential", credential);
        answer.insert(
            "routing".to_owned(),
            json!({ "frontDoor": self.routing_front_door, "headroom": self.routing_headroom }),
        );
        answer.insert("environment".to_owned(), json!(self.environment));
        answer.insert("warnings".to_owned(), json!(warnings));
        Value::Object(answer)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_supervise_prepare_fn(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    argv: &[String],
    farm: &FarmRuntime<'_>,
    selections: &agent_shim_core::launcher_core::identity::DirectorySelections,
    picked_identity: Option<&str>,
    global_default_profile: Option<&str>,
    pools: &BTreeMap<String, PoolDefinition>,
    allow_missing_config_profile: bool,
    update_mode: &str,
    update_hook: Option<&UpdateCheckHook>,
) -> crate::supervise::launch::SupervisePrepareFn {
    let paths_sup = paths.clone();
    let env_sup = env.clone();
    let argv_sup = argv.to_vec();
    let claude_home_sup = farm.claude_home.clone();
    let home_sup = farm.home.clone();
    let cwd_sup = farm.cwd.clone();
    let branch_sup = farm.branch.clone();
    let branch_det_sup = farm.branch_detached;
    let class_defaults_sup = farm.classification_defaults.clone();
    let class_overlay_sup = farm.classification_overlay.clone();
    let dir_id_sup = selections.identity.clone();
    let dir_prof_sup = selections.config_profile.clone();
    let picked_sup = picked_identity.map(str::to_owned);
    let global_prof_sup = global_default_profile.map(str::to_owned);
    let pools_sup = pools.clone();
    let update_mode_sup = update_mode.to_owned();
    let update_hook_sup = update_hook.cloned();

    Arc::new(move |supervised: &SupervisedLaunch| {
        let fs = RealConfigFs;
        let farm_fs = RealFarmFs::new();
        let run = RealRunPort;
        let log = StdioLogPort::detect();
        let farm_sup = FarmRuntime {
            fs: &farm_fs,
            claude_home: claude_home_sup.clone(),
            home: home_sup.clone(),
            cwd: cwd_sup.clone(),
            branch: branch_sup.clone(),
            branch_detached: branch_det_sup,
            classification_defaults: class_defaults_sup.clone(),
            classification_overlay: class_overlay_sup.clone(),
            now_ms: &now_epoch_ms,
            unique_suffix: next_token(),
            pid: std::process::id(),
            is_running: &real_is_process_running,
            sleep_u64: &sleep_sync_u64,
            sleep_f64: &sleep_sync,
            stale_after_ms: None,
            retry_delay_ms: None,
            max_attempts: None,
        };
        let lock_tok = next_token();
        let names_lock = real_identity_names_lock_ports(&farm_fs, &lock_tok);
        let creds = RealCredentialPort::with_cache(paths_sup.clone(), &home_sup);
        let fd_port = RealFrontDoorLaunchPort;
        let hr_port = RealHeadroomLaunchPort;
        let hold_port: Arc<dyn HoldPort + Send + Sync> = Arc::new(RealHoldPort);
        let is_alive = real_is_process_alive;
        let resolve_bin = |pinned: Option<&str>| {
            resolve_real_claude_binary(&paths_sup, &env_sup, None, pinned)
                .map_err(|e| LaunchError::refused(e.to_string()))
        };
        prepare_launch(&PrepareLaunchParams {
            paths: &paths_sup,
            fs: &fs,
            env: &env_sup,
            argv: &argv_sup,
            is_pid_alive: &is_alive,
            log: &log,
            resolve_claude_binary: &resolve_bin,
            picked_identity: picked_sup.as_deref(),
            directory_pinned_identity: dir_id_sup.as_deref(),
            directory_rule_config_profile: dir_prof_sup.as_deref(),
            cli_flag_config_profile: None,
            global_default_config_profile: global_prof_sup.as_deref(),
            pools: (!pools_sup.is_empty()).then_some(&pools_sup),
            farm: Some(&farm_sup),
            names_lock: Some(&names_lock),
            frontdoor: Some(&fd_port),
            headroom: Some(&hr_port),
            credentials: Some(&creds),
            probe_reachability: true,
            allow_missing_config_profile,
            update_mode: Some(&update_mode_sup),
            update_hook: if supervised.member.is_none() {
                update_hook_sup.as_ref()
            } else {
                None
            },
            supervised: Some(supervised),
            hold: Some(hold_port),
            has_stored_login: Some(&|fid| {
                let farm_root = join_path(&paths_sup.identities_dir, fid);
                identity_sign_in(&farm_fs, &run, &farm_root, false, None).map(|answer| {
                    answer.state != agent_shim_core::check_report::SignInState::SignedOut
                })
            }),
            has_usable_login: Some(&|fid, claude_bin| {
                let config_dir = join_path(&paths_sup.identities_dir, fid);
                stored_login_usable(&run, claude_bin, &config_dir, &env_sup)
            }),
            stage_control_plugin: None,
            provider_targets: None,
            session_id_override: None,
        })
    })
}

/// Ensures `KeychainLoginCheck` trait object isn't flagged dead if unused in non-interactive builds.
#[allow(dead_code)]
pub(crate) fn _assert_keychain_trait(_check: &dyn KeychainLoginCheck) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn unread(code: &str) -> ConfigStoreError {
        ConfigStoreError::Io {
            path: PathBuf::from("/layout/active-identity"),
            code: Some(code.to_owned()),
            message: "the system's wording".to_owned(),
        }
    }

    #[test]
    fn an_unread_file_is_reported_in_nodes_words() {
        assert_eq!(
            unread_file_message(&unread("EISDIR")),
            "EISDIR: illegal operation on a directory, read"
        );
        assert_eq!(
            unread_file_message(&unread("EACCES")),
            "EACCES: permission denied, open '/layout/active-identity'"
        );
        assert_eq!(
            unread_file_message(&unread("EIO")),
            "EIO: i/o error, open '/layout/active-identity'"
        );
        assert_eq!(
            unread_file_message(&unread("EUNKNOWN")),
            unread("EUNKNOWN").to_string()
        );
    }
}
