//! Interactive identity/profile setup wizards and displaced-identity terminal recovery
//! matching `src/identityManager.ts` (`46-94`), `src/configure.ts` (`556-627`), and
//! `src/terminalIdentity.ts`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::identity_rename::{
    IdentityRenameError, guard_identity_add_name, guard_identity_unfinished,
    remove_settled_name_renames,
};
use agent_shim_core::launcher_core::farm::{
    FarmFs, FarmLockOptions, RecoverFarmParams, recover_farm_warning,
};
use agent_shim_core::names::is_file_name;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::flatten::OVERRIDABLE_CATEGORIES;
use agent_shim_core::stores::identities::{
    add_identity, free_identity_id_for_add, identity_directory, identity_id_of, read_identity,
    require_new_identity_name, set_default_config_profile, use_identity,
};
use agent_shim_core::stores::profiles::{
    add_profile, list_profiles, read_profile, set_profile_categories,
};
use agent_shim_core::usage::store::read_usage_log;
use agent_shim_host::is_time_zone;
use agent_shim_host::keychain::{
    RealSecurityRunner, cached_credential_exists, require_no_leftover_keychain_login,
};
use agent_shim_host::tty_prompts::{
    MultiselectParams, PromptOption, PromptsPort, SelectParams, TextParams,
};
use serde_json::{Map, Value};

use super::LaunchError;
use super::real_ports::{
    RealFarmFs, next_token, real_identity_names_lock_ports, with_identity_names_lock,
};

/// Shipped category sharing defaults matching `src/config/schema.ts` and `resolve::decide::shipped_default`.
pub const SHIPPED_CATEGORY_DEFAULTS: [(&str, bool); 5] = [
    ("secret", false),
    ("runtime", false),
    ("history", true),
    ("knowledge", true),
    ("settings", true),
];

/// Human-friendly labels for each configuration category (`src/configure.ts::CATEGORY_LABELS`).
#[must_use]
pub fn category_label(category: &str) -> &'static str {
    match category {
        "secret" => "secret",
        "runtime" => "runtime",
        "history" => "history",
        "knowledge" => "knowledge",
        "settings" => "settings",
        _ => "Configuration category",
    }
}

/// Resolves each overridable category's effective boolean sharing state (`src/configure.ts`).
#[must_use]
pub fn resolve_category_state(
    category_map: Option<&Map<String, Value>>,
) -> BTreeMap<&'static str, bool> {
    let mut state = BTreeMap::new();
    for category in OVERRIDABLE_CATEGORIES {
        let explicit = category_map
            .and_then(|m| m.get(category))
            .and_then(Value::as_bool);
        let default = SHIPPED_CATEGORY_DEFAULTS
            .iter()
            .find(|(k, _)| *k == category)
            .is_some_and(|(_, v)| *v);
        state.insert(category, explicit.unwrap_or(default));
    }
    state
}

/// Validates a new configuration profile name against `is_file_name` and existing names
/// (`src/configure.ts::validateProfileName`).
#[must_use]
pub fn validate_profile_name(value: &str, existing: &[String]) -> Option<String> {
    if !is_file_name(value) {
        return Some(format!(
            "Invalid config profile name \"{value}\": a name may contain letters, numbers, '.', '_' or '-', and must not start with '.'."
        ));
    }
    if existing.iter().any(|e| e == value) {
        return Some(format!("A profile named \"{value}\" already exists."));
    }
    None
}

/// Mode selecting how [`run_profile_wizard`] obtains the profile name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileWizardMode {
    Existing(String),
    Create(String),
    PromptNew { default_new_name: Option<String> },
}

/// Output of a confirmed [`run_profile_wizard`] interaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileWizardResult {
    pub name: String,
    pub created: bool,
}

fn store_err(err: ConfigStoreError) -> LaunchError {
    LaunchError::Store(err.to_string())
}

/// Interactive create-or-edit profile wizard matching `src/configure.ts::runProfileWizard`.
///
/// # Errors
///
/// Returns [`LaunchError::Store`] or [`LaunchError::Io`] on storage/terminal failure.
pub fn run_profile_wizard(
    prompts: &dyn PromptsPort,
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    mode: ProfileWizardMode,
) -> Result<Option<ProfileWizardResult>, LaunchError> {
    let pid = std::process::id();
    let (name, created) = match mode {
        ProfileWizardMode::Existing(n) => (n, false),
        ProfileWizardMode::Create(n) => {
            add_profile(fs, paths, &n, &[], None, pid, &next_token()).map_err(store_err)?;
            (n, true)
        }
        ProfileWizardMode::PromptNew { default_new_name } => {
            let existing: Vec<String> = list_profiles(fs, paths, &mut |_, _| {})
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.name)
                .collect();
            let outcome = prompts
                .text(&TextParams {
                    message: "Name for the new configuration profile:".to_owned(),
                    placeholder: default_new_name,
                    initial_value: None,
                    validate: Some(&|value| validate_profile_name(value, &existing)),
                })
                .map_err(|e| LaunchError::Io(e.to_string()))?;
            let Some(entered) = outcome.into_option() else {
                prompts.cancel("Cancelled.");
                return Ok(None);
            };
            add_profile(fs, paths, &entered, &[], None, pid, &next_token()).map_err(store_err)?;
            (entered, true)
        }
    };

    let profile = read_profile(fs, paths, &name).map_err(store_err)?;
    let cat_map = profile
        .as_ref()
        .and_then(|v| v.get("categories"))
        .and_then(Value::as_object);
    let current = resolve_category_state(cat_map);

    let options: Vec<PromptOption> = OVERRIDABLE_CATEGORIES
        .iter()
        .map(|category| PromptOption {
            value: (*category).to_owned(),
            label: category_label(category).to_owned(),
            hint: Some(if current[*category] {
                "currently shared".to_owned()
            } else {
                "currently hidden".to_owned()
            }),
            disabled: false,
        })
        .collect();
    let initial_values: Vec<String> = OVERRIDABLE_CATEGORIES
        .iter()
        .filter(|cat| current[**cat])
        .map(|cat| (*cat).to_owned())
        .collect();

    let selected_outcome = prompts
        .multiselect(&MultiselectParams {
            message: format!("Which categories should configuration profile \"{name}\" share?"),
            options,
            initial_values,
        })
        .map_err(|e| LaunchError::Io(e.to_string()))?;
    let Some(selected) = selected_outcome.into_option() else {
        prompts.cancel("Cancelled.");
        return Ok(None);
    };

    let mut patch = Map::new();
    for category in OVERRIDABLE_CATEGORIES {
        let now_shared = selected.iter().any(|s| s == category);
        if now_shared != current[category] {
            patch.insert(category.to_owned(), Value::Bool(now_shared));
        }
    }
    if !patch.is_empty() {
        set_profile_categories(fs, paths, &name, &patch, pid, &next_token()).map_err(store_err)?;
    }

    Ok(Some(ProfileWizardResult { name, created }))
}

/// Host port checking for leftover Claude Code Keychain login entries before creating an identity.
pub trait KeychainLoginCheck {
    /// Checks `identity_dir` for a leftover Keychain login before creating `name`.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::Refused`] if a conflicting login is found.
    fn require_no_leftover_login(&self, identity_dir: &str, name: &str) -> Result<(), LaunchError>;

    /// Whether the Keychain caches a credential under `owner`, which keeps an id from a new identity.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::Refused`] when the Keychain cannot be asked.
    fn cached_credential_exists(&self, owner: &str) -> Result<bool, LaunchError>;
}

/// Real Keychain check using `agent_shim_host::keychain` on macOS and no-op elsewhere.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealKeychainLoginCheck;

impl KeychainLoginCheck for RealKeychainLoginCheck {
    fn require_no_leftover_login(&self, identity_dir: &str, name: &str) -> Result<(), LaunchError> {
        require_no_leftover_keychain_login(
            &RealSecurityRunner,
            cfg!(target_os = "macos"),
            identity_dir,
            name,
            false,
        )
        .map_err(|e| LaunchError::refused(e.message))
    }

    fn cached_credential_exists(&self, owner: &str) -> Result<bool, LaunchError> {
        if !cfg!(target_os = "macos") {
            return Ok(false);
        }
        cached_credential_exists(&RealSecurityRunner, owner)
            .map_err(|e| LaunchError::refused(e.message))
    }
}

fn rename_err(error: IdentityRenameError) -> LaunchError {
    LaunchError::Store(error.to_string())
}

/// The ids the usage log has records of, which no new identity is given.
fn logged_identity_ids(fs: &dyn ConfigFs, paths: &LayoutPaths) -> BTreeSet<String> {
    read_usage_log(fs, Path::new(&paths.usage_log_dir), None)
        .records
        .into_iter()
        .filter_map(|record| record.identity)
        .collect()
}

/// Checks that a new identity can be made as a person asks for one, before anything is asked or written, and gives the id it is to be stored under: no unfinished rename holds the name or the id, no identity has the name, the name has the shape a new one is given, nothing is filed under the id (the Keychain's cached credentials included), and, unless `keep_keychain_login` says it is wanted, the Keychain holds no Claude Code login filed for the directory.
///
/// # Errors
///
/// Returns [`LaunchError`] with the first of those that does not hold, or when the Keychain cannot be asked.
pub fn require_identity_addable(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    keychain: &dyn KeychainLoginCheck,
    keep_keychain_login: bool,
) -> Result<String, LaunchError> {
    guard_identity_add_name(fs, paths, name).map_err(rename_err)?;
    if identity_id_of(fs, paths, name)
        .map_err(store_err)?
        .is_some()
    {
        return Err(LaunchError::Store(format!(
            "An identity named \"{name}\" already exists."
        )));
    }
    require_new_identity_name(name).map_err(store_err)?;
    let logged = logged_identity_ids(fs, paths);
    // The search for a free id takes a yes or no, so a Keychain that cannot be asked is kept aside and ends the check.
    let unasked: RefCell<Option<LaunchError>> = RefCell::new(None);
    let cached = |owner: &str| {
        keychain
            .cached_credential_exists(owner)
            .unwrap_or_else(|error| {
                unasked.borrow_mut().get_or_insert(error);
                false
            })
    };
    let id = free_identity_id_for_add(fs, paths, name, &logged, Some(&cached));
    if let Some(error) = unasked.into_inner() {
        return Err(error);
    }
    if id != name {
        guard_identity_unfinished(fs, paths, &id, &format!("add identity \"{id}\""))
            .map_err(rename_err)?;
    }
    if !keep_keychain_login {
        let directory = identity_directory(paths, &id);
        keychain.require_no_leftover_login(&directory.to_string_lossy(), name)?;
    }
    Ok(id)
}

/// Creates the identity under the identity names lock, in `checked_id` when the add was checked against one (it is used only while it is still free).
///
/// # Errors
///
/// Returns [`LaunchError`] when the lock stays held, the name has been taken meanwhile, or the write fails.
pub fn add_identity_locked(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    agent: Option<&str>,
    checked_id: Option<&str>,
) -> Result<Value, LaunchError> {
    let token = next_token();
    let farm_fs = RealFarmFs::new();
    let lock_ports = real_identity_names_lock_ports(&farm_fs, &token);
    with_identity_names_lock(paths, &lock_ports, || {
        remove_settled_name_renames(fs, paths);
        guard_identity_add_name(fs, paths, name).map_err(rename_err)?;
        let logged = logged_identity_ids(fs, paths);
        add_identity(
            fs,
            paths,
            name,
            agent,
            checked_id,
            &logged,
            None,
            &is_time_zone,
            std::process::id(),
            &next_token(),
        )
        .map(|(_, created)| created)
        .map_err(store_err)
    })
    .map_err(|error| LaunchError::Store(error.to_string()))?
}

/// Interactive identity creation wizard matching `src/identityManager.ts::runIdentityWizard`.
///
/// # Errors
///
/// Returns [`LaunchError::Usage`] if `name` violates identity naming rules or has a leftover login.
pub fn run_identity_wizard(
    prompts: &dyn PromptsPort,
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    name: &str,
    keychain: &dyn KeychainLoginCheck,
    activate: bool,
) -> Result<bool, LaunchError> {
    // Checked before the question, so nobody is asked to create what would then be refused; the refusal of a leftover login names the flag of `identity add` that keeps it, since this offer has none.
    require_new_identity_name(name).map_err(store_err)?;
    let checked_id = require_identity_addable(fs, paths, name, keychain, false)?;

    let choice = prompts
        .select(&SelectParams {
            message: format!("No identity named \"{name}\" exists yet. Create it now?"),
            options: vec![
                PromptOption::new("create", "Create it"),
                PromptOption::new("cancel", "Cancel"),
            ],
            initial_value: None,
        })
        .map_err(|e| LaunchError::Io(e.to_string()))?;
    if choice.into_option().as_deref() != Some("create") {
        return Ok(false);
    }

    add_identity_locked(fs, paths, name, None, Some(&checked_id))?;
    let pid = std::process::id();

    let profile_choice = prompts
        .select(&SelectParams {
            message: format!("Create a default configuration profile for \"{name}\"?"),
            options: vec![
                PromptOption::new("create", "Create and configure a profile"),
                PromptOption::new("skip", "Skip for now"),
            ],
            initial_value: Some("skip".to_owned()),
        })
        .map_err(|e| LaunchError::Io(e.to_string()))?;
    if profile_choice.into_option().as_deref() == Some("create")
        && let Some(res) = run_profile_wizard(
            prompts,
            fs,
            paths,
            ProfileWizardMode::PromptNew {
                default_new_name: Some(name.to_owned()),
            },
        )?
    {
        set_default_config_profile(
            fs,
            paths,
            name,
            Some(&res.name),
            &is_time_zone,
            pid,
            &next_token(),
        )
        .map_err(store_err)?;
    }

    if !activate {
        prompts.outro(&format!("Identity \"{name}\" is set up."));
        return Ok(true);
    }
    use_identity(fs, paths, name, &is_time_zone, pid, &next_token()).map_err(store_err)?;
    prompts.outro(&format!("Identity \"{name}\" is set up and active."));
    Ok(true)
}

/// Ensures `name` is ready for a terminal launch: if an interrupted resync displaced
/// `identity.json`, recovers its farm first; otherwise offers `run_wizard`
/// (`src/terminalIdentity.ts::readyTerminalIdentity`).
///
/// # Errors
///
/// Returns [`LaunchError`] if farm recovery fails due to lock contention or store error.
#[allow(clippy::too_many_arguments)]
pub fn ready_terminal_identity(
    paths: &LayoutPaths,
    fs: &dyn ConfigFs,
    farm_fs: &dyn FarmFs,
    name: &str,
    now_ms: &dyn Fn() -> f64,
    lock: &FarmLockOptions<'_>,
    classification_defaults: &Value,
    classification_overlay: Option<&Value>,
    warn: &mut dyn FnMut(&str),
    run_wizard: &mut dyn FnMut(&str) -> Result<bool, LaunchError>,
) -> Result<bool, LaunchError> {
    if read_identity(fs, paths, name, &is_time_zone)
        .map_err(store_err)?
        .is_some()
    {
        return Ok(true);
    }
    let Some(id) = identity_id_of(fs, paths, name).map_err(store_err)? else {
        return run_wizard(name);
    };
    let classification = agent_shim_core::launcher_core::farm::ClassificationPair {
        defaults: classification_defaults,
        overlay: classification_overlay,
    };
    recover_farm_warning(
        &RecoverFarmParams {
            fs: farm_fs,
            identities_dir: &paths.identities_dir,
            identity: &id,
            now: now_ms,
            lock: *lock,
            classification: Some(classification),
        },
        warn,
    )
    .map_err(|e| LaunchError::refused(e.to_string()))?;
    Ok(true)
}
