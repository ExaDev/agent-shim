//! Whether a route override's target is one the door can route, read from the configuration: the check `agent-shim route set` and the door's `config.route.set` share, so both refuse the same writes.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::families::{FAMILY_PREFIX, Family, family_named};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::selectors::{Lookup, SelectorPorts, Target};
use agent_shim_core::stores::identities::list_identities;
use agent_shim_core::stores::models::read_models;
use agent_shim_core::stores::pools::read_pools;
use agent_shim_core::stores::profiles::list_profiles;
use agent_shim_core::stores::providers::list_provider_names;
use agent_shim_core::stores::route_overrides::{
    OverrideNames, RouteOverrideScope, describe_scope, json_quoted, override_scope_problem,
    override_target_problem, read_route_overrides, require_named_scope, with_route_override,
    write_route_overrides,
};
use agent_shim_host::is_time_zone;
use serde_json::Value;

use crate::provider_route::{
    CachingCatalogueModels, DoorConfigFs, LocalStateFault, ProviderLookup, ProviderReads,
    SelectorStateLookup, families_of,
};
use crate::selector_state::ConfigSelectorState;
use crate::state::DoorFs;

/// Where a check reads the configuration, and what the providers offer.
pub struct TargetSources {
    pub fs: Arc<dyn DoorFs>,
    pub paths: LayoutPaths,
    pub now_ms: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// The directory a pool is ranked for.
    pub home: String,
    /// Every `<provider>/<model>` the defined providers offer, which a model family is built from.
    pub offered: Vec<String>,
}

/// What a selector is expanded against when no request is being served: the configuration as it is now.
pub struct ConfigTargetPorts {
    /// Whether the facts a running session supplies are taken as a running session supplies them (`staticSelectorPorts`): a class on the Anthropic route has an id, the selected identity is another login, and a pool whose members are all refused still names its first member.
    static_view: bool,
    fs: Arc<dyn ConfigFs + Send + Sync>,
    paths: LayoutPaths,
    state: ConfigSelectorState,
    reads: ProviderReads,
    families: Vec<Family>,
    route_provider: Option<String>,
}

impl fmt::Debug for ConfigTargetPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigTargetPorts")
            .field("static_view", &self.static_view)
            .field("route_provider", &self.route_provider)
            .finish_non_exhaustive()
    }
}

impl ConfigTargetPorts {
    /// The ports an override's target is checked with (`routeTargetPorts`), as a session on `route_provider` would see them.
    #[must_use]
    pub fn for_override(
        sources: TargetSources,
        route_provider: Option<String>,
        models: Option<&Value>,
    ) -> Self {
        Self::build(sources, route_provider, models, true)
    }

    /// The ports with no session running (`cliSelectorPorts`).
    #[must_use]
    pub fn live(
        sources: TargetSources,
        route_provider: Option<String>,
        models: Option<&Value>,
    ) -> Self {
        Self::build(sources, route_provider, models, false)
    }

    fn build(
        sources: TargetSources,
        route_provider: Option<String>,
        models: Option<&Value>,
        static_view: bool,
    ) -> Self {
        let TargetSources {
            fs: door_fs,
            paths,
            now_ms,
            home,
            offered,
        } = sources;
        let fs: Arc<dyn ConfigFs + Send + Sync> = Arc::new(DoorConfigFs(Arc::clone(&door_fs)));
        let catalogues = Arc::new(CachingCatalogueModels::new(
            Arc::clone(&door_fs),
            PathBuf::from(&paths.catalogue_dir),
        ));
        let families = families_of(&offered, models);
        let models = models.cloned();
        Self {
            static_view,
            state: ConfigSelectorState {
                fs: Arc::clone(&fs),
                paths: paths.clone(),
                now_ms,
                home,
            },
            reads: ProviderReads::new(
                door_fs,
                paths.clone(),
                Arc::new(move |_| Ok(models.clone())),
                Some(catalogues),
            ),
            fs,
            paths,
            families,
            route_provider,
        }
    }
}

/// A read that failed for the moment, in the words a check made by hand reports it in.
fn unread(fault: &LocalStateFault) -> String {
    format!("it cannot be read ({})", fault.detail())
}

impl SelectorPorts for ConfigTargetPorts {
    fn profile(&self, name: &str) -> Lookup<Option<String>> {
        self.state
            .profile(name)
            .unwrap_or_else(|fault| Lookup::Invalid(unread(&fault)))
    }

    fn identity(&self, name: &str) -> Lookup<Option<String>> {
        self.state
            .identity(name)
            .unwrap_or_else(|fault| Lookup::Invalid(unread(&fault)))
    }

    fn pool(&self, name: &str) -> Lookup<()> {
        self.state
            .pool(name)
            .unwrap_or_else(|fault| Lookup::Invalid(unread(&fault)))
    }

    fn pool_pick(&self, name: &str) -> Result<String, String> {
        let live = self
            .state
            .pool_pick(name)
            .unwrap_or_else(|fault| Err(unread(&fault)));
        if !self.static_view || live.is_ok() {
            return live;
        }
        // A refusal is the moment's ranking: a check outside any session takes the pool to pick its first member.
        let first_member = read_pools(self.fs.as_ref(), &self.paths, &is_time_zone)
            .ok()
            .and_then(|pools| pools.get(name).cloned())
            .and_then(|pool| pool.get("identities").and_then(Value::as_array).cloned())
            .and_then(|members| members.into_iter().next())
            .and_then(|member| match member {
                Value::String(identity) => Some(identity),
                other => other
                    .get("identity")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        first_member.map_or(live, Ok)
    }

    fn provider(&self, name: &str) -> Lookup<()> {
        match self.reads.lookup_provider(name) {
            Ok(ProviderLookup::Found(_)) => Lookup::Found(()),
            Ok(ProviderLookup::Invalid(reason)) => Lookup::Invalid(reason),
            Ok(ProviderLookup::Absent) => Lookup::Absent,
            Err(fault) => Lookup::Invalid(unread(&fault)),
        }
    }

    fn provider_target(&self, provider: &str, target: &Target) -> Result<String, String> {
        self.reads
            .selector_target(provider, target, None)
            .unwrap_or_else(|fault| Err(unread(&fault)))
    }

    fn family(&self, key: &str) -> bool {
        family_named(&self.families, &format!("{FAMILY_PREFIX}{key}")).is_some()
    }

    fn same_login(&self, identity: &str, session_identity_id: &str) -> Result<bool, String> {
        if self.static_view {
            return Ok(false);
        }
        self.state
            .same_login(identity, session_identity_id)
            .unwrap_or_else(|fault| Err(unread(&fault)))
    }

    fn claude_name_of(&self, tier: &str) -> Option<String> {
        self.static_view.then(|| format!("claude-{tier}"))
    }

    fn route_provider(&self) -> Option<String> {
        self.route_provider.clone()
    }
}

/// Why an override was not set.
#[derive(Debug)]
pub enum SetOverrideError {
    /// The configuration does not define what the scope or the target names.
    Refused(String),
    Store(ConfigStoreError),
}

impl From<ConfigStoreError> for SetOverrideError {
    fn from(error: ConfigStoreError) -> Self {
        Self::Store(error)
    }
}

/// The names an override's scope and target are checked against: what is defined in the configuration now.
fn override_names<'a>(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    models: Option<&Value>,
    family: &'a dyn Fn(&str) -> bool,
) -> Result<OverrideNames<'a>, ConfigStoreError> {
    let providers: BTreeSet<String> = list_provider_names(fs, Path::new(&paths.providers_dir))?
        .into_iter()
        .collect();
    let identities = list_identities(fs, paths, &is_time_zone)?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    let profiles = list_profiles(fs, paths, &mut |_, _| {})?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    let pools = read_pools(fs, paths, &is_time_zone)?
        .keys()
        .cloned()
        .collect();
    let virtual_models = models
        .and_then(|models| models.get("virtual"))
        .and_then(Value::as_object)
        .map(|virtuals| virtuals.keys().cloned().collect())
        .unwrap_or_default();
    Ok(OverrideNames {
        providers,
        identities,
        profiles,
        pools,
        virtual_models,
        family,
    })
}

/// Sets one override after checking it against the configuration as the door would route it (`setRouteOverride`), and returns the overrides as written.
///
/// # Errors
///
/// Refuses a scope or target the configuration does not define, and returns the store's faults.
pub fn set_route_override(
    sources: TargetSources,
    scope: &RouteOverrideScope,
    model: &str,
    target: &str,
    pid: u32,
    token: &str,
) -> Result<Value, SetOverrideError> {
    require_named_scope(scope)?;
    let models = read_models(
        &DoorConfigFs(Arc::clone(&sources.fs)),
        &sources.paths,
        &is_time_zone,
    )?;
    let route_provider = match scope {
        RouteOverrideScope::Provider(provider) => Some(provider.clone()),
        _ => None,
    };
    let ports = ConfigTargetPorts::for_override(sources, route_provider, models.as_ref());
    let (fs, paths) = (ports.fs.as_ref(), &ports.paths);
    let family = |key: &str| ports.family(key);
    let names = override_names(fs, paths, models.as_ref(), &family)?;
    if let Some(problem) = override_scope_problem(scope, &names) {
        return Err(SetOverrideError::Refused(format!(
            "Cannot set an override {}: {problem}.",
            describe_scope(scope)
        )));
    }
    if let Some(problem) = override_target_problem(target, &names, Some(&ports)) {
        return Err(SetOverrideError::Refused(format!(
            "Cannot route {} to {}: {problem}.",
            json_quoted(model),
            json_quoted(target)
        )));
    }
    let current = read_route_overrides(fs, paths)?;
    let updated = with_route_override(&current, scope, model, Some(target))?;
    write_route_overrides(fs, paths, &updated, pid, token)?;
    Ok(updated)
}
