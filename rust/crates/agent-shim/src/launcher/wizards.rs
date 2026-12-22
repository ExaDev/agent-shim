//! Interactive identity/profile setup wizards and displaced-identity terminal recovery
//! matching `src/identityManager.ts` (`46-94`), `src/configure.ts` (`556-627`), and
//! `src/terminalIdentity.ts`.

use std::collections::{BTreeMap, BTreeSet};

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::launcher_core::farm::{
    FarmFs, FarmLockOptions, RecoverFarmParams, recover_farm_warning,
};
use agent_shim_core::names::is_file_name;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::flatten::OVERRIDABLE_CATEGORIES;
use agent_shim_core::stores::identities::{
    add_identity, identity_directory, identity_id_of, read_identity, set_default_config_profile,
    use_identity,
};
use agent_shim_core::stores::profiles::{
    add_profile, list_profiles, read_profile, set_profile_categories,
};
use agent_shim_host::is_time_zone;
use agent_shim_host::keychain::{RealSecurityRunner, require_no_leftover_keychain_login};
use agent_shim_host::tty_prompts::{
    MultiselectParams, PromptOption, PromptsPort, SelectParams, TextParams,
};
use serde_json::{Map, Value};

use super::LaunchError;
use super::real_ports::next_token;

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
    if !is_file_name(name) {
        return Err(LaunchError::Usage(format!(
            "\"{name}\" is not a valid identity name — identity names must start with a letter or number and may then contain letters, numbers, dots, hyphens, underscores, and at signs."
        )));
    }
    let candidate_dir = identity_directory(paths, name);
    keychain.require_no_leftover_login(&candidate_dir.to_string_lossy(), name)?;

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

    let pid = std::process::id();
    let logged_ids = BTreeSet::new();
    add_identity(
        fs,
        paths,
        name,
        None,
        None,
        &logged_ids,
        None,
        &is_time_zone,
        pid,
        &next_token(),
    )
    .map_err(store_err)?;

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
