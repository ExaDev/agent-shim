//! The person's configuration a selector (`auto/<selector>`) names, read fresh each time it is asked, so a profile, identity or pool edited while a session runs is what its next request expands against. The door and the CLI's explanation of a selector read it through the same code, so they say the same of the same files.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError, config_fault_of};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::identity::{
    LoadCascadeSourcesParams, MemberProviderOutcome, MemberProviderParams, load_cascade_sources,
    read_directory_selections, resolve_member_provider,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::extends::{ProfileSource, linearise_profile};
use agent_shim_core::selectors::Lookup;
use agent_shim_core::stores::identities::{identity_id_of, read_identity};
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::stores::profiles::read_profile;
use agent_shim_core::usage::pick::PoolReturnTarget;
use agent_shim_core::usage::pool_pick::{
    PoolDefinition, PoolGraphError, ProviderResolution, RankPoolGraphInput, rank_pool_graph,
    read_sticky_pick,
};
use agent_shim_core::usage::store::{AccountFault, read_account_metadata_strict};
use agent_shim_core::usage::windows::login_key_of;
use agent_shim_host::{is_time_zone, parse_url};
use serde_json::Value;

use crate::provider_route::{LocalStateFault, SelectorStateLookup};

/// The selector state read from the configuration under `paths`. A pool is ranked as `agent-shim pool pick <pool>` ranks it from the directory `home`: the last pick recorded for that directory, and each member's provider as a launch from it resolves it. Nothing is recorded.
pub struct ConfigSelectorState {
    pub fs: Arc<dyn ConfigFs + Send + Sync>,
    pub paths: LayoutPaths,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub home: String,
}

impl fmt::Debug for ConfigSelectorState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigSelectorState")
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

/// The provider each pool member's launch from `cwd` would use, as a launch that passes no flag and has no environment of its own resolves it. The door's environment is never a caller's.
pub struct MemberProviders<'a> {
    fs: &'a dyn ConfigFs,
    paths: &'a LayoutPaths,
    home: &'a str,
    cwd: &'a str,
    env: BTreeMap<String, String>,
    directory_profile: Option<String>,
    global_profile: Option<String>,
}

impl fmt::Debug for MemberProviders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemberProviders")
            .field("cwd", &self.cwd)
            .finish_non_exhaustive()
    }
}

fn is_readable(dir: &str) -> bool {
    std::fs::read_dir(dir).is_ok()
}

impl<'a> MemberProviders<'a> {
    /// Reads what the configuration of `cwd` selects.
    ///
    /// # Errors
    ///
    /// Returns the fault of a configuration file that cannot be read.
    pub fn load(
        fs: &'a dyn ConfigFs,
        paths: &'a LayoutPaths,
        home: &'a str,
        cwd: &'a str,
    ) -> Result<Self, ConfigStoreError> {
        let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
            fs,
            paths,
            home,
            cwd,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            base_config_profile: None,
            cli_override: None,
        })?;
        let global_profile = loaded
            .global_config
            .as_ref()
            .and_then(|config| config.get("defaultConfigProfile"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Self {
            fs,
            paths,
            home,
            cwd,
            env: BTreeMap::new(),
            directory_profile: read_directory_selections(&loaded.levels).config_profile,
            global_profile,
        })
    }

    /// The provider `member`'s launch would use.
    #[must_use]
    pub fn of(&self, member: &str) -> ProviderResolution {
        let outcome = resolve_member_provider(&MemberProviderParams {
            fs: self.fs,
            paths: self.paths,
            env: &self.env,
            member,
            cli_provider: None,
            cli_flag_config_profile: None,
            directory_rule_config_profile: self.directory_profile.as_deref(),
            global_default_config_profile: self.global_profile.as_deref(),
            home: self.home,
            cwd: self.cwd,
            is_time_zone: &is_time_zone,
            is_readable: &is_readable,
            parse_url: &parse_url,
        });
        match outcome {
            Ok(MemberProviderOutcome::Selected(None)) => ProviderResolution::ClaudeAccount,
            Ok(MemberProviderOutcome::Selected(Some(provider))) => {
                ProviderResolution::Provider(provider)
            }
            Ok(MemberProviderOutcome::Unreadable { named, reason }) => {
                ProviderResolution::Unreadable { named, reason }
            }
            Err(error) => ProviderResolution::Unreadable {
                named: None,
                reason: config_fault_of(&error),
            },
        }
    }
}

/// Why the `what` named `name` cannot be used, for a refusal the session's client reads: the class or code of the fault and the command that says more, never the fault's own message, which names files.
fn reason_of(what: &str, name: &str, error: &ConfigStoreError) -> String {
    if matches!(error, ConfigStoreError::DuplicateIdentityName(_)) {
        return format!(
            "identity name \"{name}\" is claimed by more than one identity, so nothing that names it can be resolved: rename all but one (agent-shim doctor names them)"
        );
    }
    format!(
        "the {what} \"{name}\" cannot be read ({}): agent-shim doctor says what is wrong",
        config_fault_of(error)
    )
}

/// Why pool `name` picks no member, naming the one back soonest when the ranking knows it.
#[must_use]
pub fn pool_refusal(name: &str, earliest: Option<&PoolReturnTarget>) -> String {
    let back = earliest
        .and_then(|earliest| Some((earliest, iso_of(earliest.at_ms)?)))
        .map_or_else(String::new, |(earliest, at)| {
            format!("; the earliest back is {} at {at}", earliest.identity)
        });
    format!("every member of pool \"{name}\" is refused right now{back}")
}

/// `error` when it is a failure of the moment, which fails the request and is never an answer about the file.
fn of_the_moment(error: &ConfigStoreError) -> Result<(), LocalStateFault> {
    match LocalStateFault::from_config_error(error) {
        transient @ LocalStateFault::Transient(_) => Err(transient),
        LocalStateFault::Config(_) => Ok(()),
    }
}

fn looked_up<T>(
    what: &str,
    name: &str,
    read: Result<Option<T>, ConfigStoreError>,
) -> Result<Lookup<T>, LocalStateFault> {
    match read {
        Ok(Some(value)) => Ok(Lookup::Found(value)),
        // A name that could name no file (a path, a NUL) comes from the request and not from a file: no entry is called that.
        Ok(None) | Err(ConfigStoreError::UnsafeName { .. }) => Ok(Lookup::Absent),
        Err(error) => {
            of_the_moment(&error)?;
            Ok(Lookup::Invalid(reason_of(what, name, &error)))
        }
    }
}

impl ConfigSelectorState {
    /// The provider a profile's launch names once its `extends` chain is applied: the last of the chain, base first, that names one.
    fn profile_provider(&self, name: &str) -> Result<Option<Option<String>>, ConfigStoreError> {
        let provider_of = |profile: &Value| {
            profile
                .get("launch")
                .and_then(|launch| launch.get("provider"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        if read_profile(&*self.fs, &self.paths, name)?.is_none() {
            return Ok(None);
        }
        let chain = linearise_profile(name, &|candidate| {
            read_profile(&*self.fs, &self.paths, candidate)
                .ok()
                .flatten()
                .map(|profile| ProfileSource {
                    profile,
                    entry_order: None,
                    filepath: None,
                })
        });
        let mut provider = None;
        for candidate in chain.order {
            if let Some(named) = read_profile(&*self.fs, &self.paths, &candidate)?
                .as_ref()
                .and_then(provider_of)
            {
                provider = Some(named);
            }
        }
        Ok(Some(provider))
    }

    /// The member a pool's ranking picks right now, or the refusal saying every one is refused.
    fn ranked(&self, name: &str) -> Result<Result<String, String>, ConfigStoreError> {
        let pools: BTreeMap<String, PoolDefinition> =
            read_pools(&*self.fs, &self.paths, &is_time_zone)?
                .iter()
                .filter_map(|(pool, value)| Some((pool.clone(), PoolDefinition::from_json(value)?)))
                .collect();
        let members = MemberProviders::load(&*self.fs, &self.paths, &self.home, &self.home)?;
        let provider_of = |member: &str| members.of(member);
        let (sticky, _) = read_sticky_pick(
            &*self.fs,
            Path::new(&self.paths.usage_picks_file),
            &self.home,
        );
        let id_of = |member: &str| {
            identity_id_of(&*self.fs, &self.paths, member)
                .ok()
                .flatten()
        };
        let graph = rank_pool_graph(&RankPoolGraphInput {
            fs: &*self.fs,
            paths: &self.paths,
            pools: &pools,
            pool_name: name,
            now_ms: (self.now_ms)(),
            sticky: sticky.as_ref(),
            resuming: false,
            resume_context_tokens: None,
            committed_context_tokens: None,
            identity_id_of: &id_of,
            provider_of: Some(&provider_of),
        });
        Ok(match graph {
            Ok(graph) => graph
                .ranking
                .pick
                .map(|pick| pick.identity)
                .ok_or_else(|| pool_refusal(name, graph.ranking.earliest_return.as_ref())),
            Err(error) => {
                let class = match error {
                    PoolGraphError::UndefinedPool { .. } => "PoolNotFoundError",
                    PoolGraphError::Cycle { .. } => "PoolCycleError",
                    PoolGraphError::Io(_) => "Error",
                };
                Err(format!(
                    "the pool \"{name}\" cannot be read ({class}): agent-shim doctor says what is wrong, or run agent-shim pool pick {name}"
                ))
            }
        })
    }

    /// The login the identity stored under `id` holds, when its account names one.
    fn login_of_id(&self, id: &str) -> Result<Option<String>, LocalStateFault> {
        match read_account_metadata_strict(&*self.fs, Path::new(&self.paths.identities_dir), id) {
            Ok(account) => Ok(account.as_ref().and_then(login_key_of)),
            Err(error) if error.fault == AccountFault::Transient => {
                Err(LocalStateFault::Transient(error.detail))
            }
            Err(_) => Ok(None),
        }
    }
}

impl SelectorStateLookup for ConfigSelectorState {
    fn profile(&self, name: &str) -> Result<Lookup<Option<String>>, LocalStateFault> {
        looked_up("configuration profile", name, self.profile_provider(name))
    }

    fn identity(&self, name: &str) -> Result<Lookup<Option<String>>, LocalStateFault> {
        let read = read_identity(&*self.fs, &self.paths, name, &is_time_zone).map(|identity| {
            identity.map(|identity| {
                identity
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        });
        looked_up("identity", name, read)
    }

    fn pool(&self, name: &str) -> Result<Lookup<()>, LocalStateFault> {
        let read = read_pools(&*self.fs, &self.paths, &is_time_zone)
            .map(|pools| pools.contains_key(name).then_some(()));
        looked_up("pool", name, read)
    }

    fn pool_pick(&self, name: &str) -> Result<Result<String, String>, LocalStateFault> {
        match self.ranked(name) {
            Ok(pick) => Ok(pick),
            Err(error) => {
                of_the_moment(&error)?;
                Ok(Err(format!(
                    "{}, or run agent-shim pool pick {name}",
                    reason_of("pool", name, &error)
                )))
            }
        }
    }

    fn same_login(
        &self,
        identity: &str,
        session_identity_id: &str,
    ) -> Result<Result<bool, String>, LocalStateFault> {
        // The identity is found by its name as it is now and compared by id with the session's, so a name a renamed identity used to hold never stands for the session's.
        let id = match identity_id_of(&*self.fs, &self.paths, identity) {
            Ok(Some(id)) => id,
            Ok(None) => return Ok(Ok(false)),
            Err(error) => {
                of_the_moment(&error)?;
                return Ok(Err(reason_of("identity", identity, &error)));
            }
        };
        if id == session_identity_id {
            return Ok(Ok(true));
        }
        let login = self.login_of_id(&id)?;
        Ok(Ok(
            login.is_some() && login == self.login_of_id(session_identity_id)?
        ))
    }
}
