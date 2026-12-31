//! Provider selection, credential resolution, routed-model credential preflight, and `/model` picker settings assembly.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError};
use agent_shim_core::credentials::{
    CREDENTIAL_UNAVAILABLE_EXIT, CredentialBlock, CredentialPort, CredentialResolution,
    CredentialSource, CredentialTarget, ResolveCredentialParams, ResolvedCredential,
    resolve_credential,
};
use agent_shim_core::families::{FAMILY_PREFIX, build_families, expand_family_members};
use agent_shim_core::launcher_core::catalogue::{
    CatalogueModel, catalogue_matches_settings, parse_catalogue_cache, parse_catalogue_settings,
};
use agent_shim_core::launcher_core::identity::cascade_provider_name;
use agent_shim_core::launcher_core::model_picker::{
    model_picker_settings_from_rows, provider_model_rows, routed_model_rows,
};
use agent_shim_core::models::IdentityAssertions;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::resolve::walk::CascadeInput;
use agent_shim_core::stores::providers::{
    list_provider_names, list_providers, read_provider, selected_provider_name,
};
use agent_shim_door::keepers::{
    CatalogueOwner, FingerprintError, OnUnreadable, StoredCatalogue, TolerantReader,
    UnreadableCatalogueError, parse_catalogue_binding, saved_catalogue_fingerprint,
};
use agent_shim_door::provider_route::{DoorConfigFs, LocalStateFault, parse_credential_block};
use agent_shim_door::real_port::real_is_process_alive;
use agent_shim_door::state::{
    DoorFs, RealDoorFs, read_front_door_codex_record, read_front_door_state,
};
use agent_shim_host::parse_url;
use serde_json::{Map, Value};

use super::LaunchError;

/// Selected provider name and validated JSON definition (before any secret resolution).
#[derive(Clone, Debug, PartialEq)]
pub struct SelectedProvider {
    pub name: String,
    pub definition: Value,
}

/// Selected provider paired with its resolved credential.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedProvider {
    pub name: String,
    pub definition: Value,
    pub credential: ResolvedCredential,
}

/// Parameters controlling which provider name is chosen for a launch.
pub struct ProviderNamingParams<'a> {
    pub fs: &'a dyn ConfigFs,
    pub paths: &'a LayoutPaths,
    pub cli_provider: Option<&'a str>,
    pub cascade: Option<&'a CascadeInput<'a>>,
    pub identity_provider: Option<&'a str>,
}

fn store_err_to_launch(err: ConfigStoreError) -> LaunchError {
    LaunchError::Store(err.to_string())
}

fn provider_kind(definition: &Value) -> &str {
    definition
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http")
}

/// Whether `definition` defines a credential-less router provider.
#[must_use]
pub fn is_router_provider(definition: &Value) -> bool {
    provider_kind(definition) == "router"
}

/// Resolves the canonical provider name from CLI flag, cascade `launch.provider`, or identity `provider`.
#[must_use]
pub fn pick_provider_name(params: &ProviderNamingParams<'_>) -> Option<String> {
    let cascade_owned = params
        .cascade
        .and_then(|c| cascade_provider_name(c, params.identity_provider));
    selected_provider_name(
        params.fs,
        params.paths,
        params.cli_provider,
        cascade_owned.as_deref(),
        params.identity_provider,
        &parse_url,
    )
}

/// Selects the launch's provider and reads its definition without resolving credentials.
///
/// # Errors
///
/// Returns [`LaunchError::Refused`] (exit 1) when the named provider does not exist or fails validation.
pub fn select_provider(
    params: &ProviderNamingParams<'_>,
) -> Result<Option<SelectedProvider>, LaunchError> {
    let Some(name) = pick_provider_name(params) else {
        return Ok(None);
    };
    let definition = match read_provider(params.fs, params.paths, &name, &parse_url) {
        Ok(Some(def)) => def,
        Ok(None) => {
            let known = list_provider_names(params.fs, Path::new(&params.paths.providers_dir))
                .unwrap_or_default();
            let suffix = if known.is_empty() {
                "No providers are defined yet; run `agent-shim provider add`.".to_owned()
            } else {
                format!("Known providers: {}.", known.join(", "))
            };
            return Err(LaunchError::refused(format!(
                "agent-shim: no provider named \"{name}\". {suffix}"
            )));
        }
        Err(err) => return Err(store_err_to_launch(err)),
    };
    Ok(Some(SelectedProvider { name, definition }))
}

fn parse_provider_credential_block(
    provider_name: &str,
    definition: &Value,
) -> Result<Option<CredentialBlock>, LaunchError> {
    let Some(cred_val) = definition.get("credential").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    parse_credential_block(cred_val).map(Some).ok_or_else(|| {
        LaunchError::refused(format!(
            "agent-shim: provider {provider_name} has an invalid credential block"
        ))
    })
}

/// Resolves the launch's provider definition AND its credential (unless `router`).
///
/// # Errors
///
/// Returns [`LaunchError::Refused`] (exit `CREDENTIAL_UNAVAILABLE_EXIT` when credential sources fail,
/// or exit 1 when missing provider / missing credential port).
pub fn resolve_provider(
    params: &ProviderNamingParams<'_>,
    env: &BTreeMap<String, String>,
    credentials: Option<&dyn CredentialPort>,
) -> Result<Option<ResolvedProvider>, LaunchError> {
    let Some(SelectedProvider { name, definition }) = select_provider(params)? else {
        return Ok(None);
    };
    if is_router_provider(&definition) {
        return Ok(Some(ResolvedProvider {
            name,
            definition,
            credential: ResolvedCredential {
                target: CredentialTarget::Bearer,
                token: String::new(),
                source: CredentialSource::Env {
                    env: "AGENT_SHIM_ROUTER".to_owned(),
                },
                warnings: Vec::new(),
                cached_at: None,
            },
        }));
    }
    let Some(block) = parse_provider_credential_block(&name, &definition)? else {
        // Providers without a credential block (e.g. local OAuth-backed providers) carry an empty placeholder.
        return Ok(Some(ResolvedProvider {
            name,
            definition,
            credential: ResolvedCredential {
                target: CredentialTarget::Bearer,
                token: String::new(),
                source: CredentialSource::Env {
                    env: "AGENT_SHIM_PROVIDER_OAUTH".to_owned(),
                },
                warnings: Vec::new(),
                cached_at: None,
            },
        }));
    };
    let Some(port) = credentials else {
        return Err(LaunchError::refused(format!(
            "agent-shim: provider {name} needs its credential resolved, but this launcher has no credential port wired"
        )));
    };
    let subject = format!("provider {name}");
    match resolve_credential(&ResolveCredentialParams {
        credential: &block,
        env,
        port,
        subject: &subject,
        cache_key: None,
        refresh: false,
    }) {
        CredentialResolution::Resolved(credential) => Ok(Some(ResolvedProvider {
            name,
            definition,
            credential,
        })),
        CredentialResolution::Unavailable { message, .. } => Err(LaunchError::Refused {
            message: format!("agent-shim: {message}"),
            exit_code: CREDENTIAL_UNAVAILABLE_EXIT,
        }),
    }
}

fn string_pairs_of(val: Option<&Value>) -> Vec<(String, String)> {
    val.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|pair| {
                    let arr = pair.as_array()?;
                    Some((
                        arr.first()?.as_str()?.to_owned(),
                        arr.get(1)?.as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn string_groups_of(val: Option<&Value>) -> Vec<Vec<String>> {
    val.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|group| {
                    group.as_array().map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Checks every provider referenced by `models` (`virtual` members and `tiers`), expanding
/// `family:` refs and ignoring `acct:` and nested virtual names.
///
/// # Errors
///
/// Returns a single [`LaunchError::Refused`] combining all unreachable/missing provider errors,
/// exiting `CREDENTIAL_UNAVAILABLE_EXIT` (64) when any credential fails, or exit 1 otherwise.
pub fn resolve_routed_provider_credentials(
    fs: &dyn ConfigFs,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    credentials: Option<&dyn CredentialPort>,
    models: Option<&Value>,
    targets_fn: &dyn Fn() -> Vec<String>,
) -> Result<Vec<String>, LaunchError> {
    let Some(models_val) = models else {
        return Ok(Vec::new());
    };
    let virtual_names: BTreeSet<String> = models_val
        .get("virtual")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();

    let assertions = IdentityAssertions {
        same: string_groups_of(models_val.get("same")),
        distinct: string_pairs_of(models_val.get("distinct")),
    };
    let family_settings: Vec<(String, Value)> = models_val
        .get("families")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    let mut cached_targets: Option<Vec<String>> = None;
    let mut provider_names = BTreeSet::new();

    fn collect(
        r: &str,
        virtual_names: &BTreeSet<String>,
        assertions: &IdentityAssertions,
        family_settings: &[(String, Value)],
        targets_fn: &dyn Fn() -> Vec<String>,
        cached_targets: &mut Option<Vec<String>>,
        provider_names: &mut BTreeSet<String>,
    ) {
        if r.starts_with(FAMILY_PREFIX) {
            let refs = cached_targets.get_or_insert_with(targets_fn);
            let families = build_families(refs, assertions, family_settings);
            for target in expand_family_members(&[r.to_owned()], &families) {
                collect(
                    &target,
                    virtual_names,
                    assertions,
                    family_settings,
                    targets_fn,
                    cached_targets,
                    provider_names,
                );
            }
            return;
        }
        if r.starts_with("acct:") || virtual_names.contains(r) {
            return;
        }
        if let Some((provider, _)) = r.split_once('/')
            && !provider.is_empty()
        {
            provider_names.insert(provider.to_owned());
        }
    }

    if let Some(virtual_map) = models_val.get("virtual").and_then(Value::as_object) {
        for model in virtual_map.values() {
            if let Some(members) = model.get("members").and_then(Value::as_array) {
                for member in members.iter().filter_map(Value::as_str) {
                    collect(
                        member,
                        &virtual_names,
                        &assertions,
                        &family_settings,
                        targets_fn,
                        &mut cached_targets,
                        &mut provider_names,
                    );
                }
            }
        }
    }
    if let Some(tiers) = models_val.get("tiers").and_then(Value::as_object) {
        for r in tiers.values().filter_map(Value::as_str) {
            collect(
                r,
                &virtual_names,
                &assertions,
                &family_settings,
                targets_fn,
                &mut cached_targets,
                &mut provider_names,
            );
        }
    }

    if provider_names.is_empty() {
        return Ok(Vec::new());
    }
    let sorted: Vec<String> = provider_names.into_iter().collect();
    let Some(port) = credentials else {
        return Err(LaunchError::refused(format!(
            "agent-shim: the models block routes to providers {}, which need their credentials resolved, but this launcher has no credential port wired",
            sorted.join(", ")
        )));
    };

    let mut failures = Vec::new();
    let mut credential_failure = false;
    for name in &sorted {
        let definition = match read_provider(fs, paths, name, &parse_url) {
            Ok(Some(def)) => def,
            Ok(None) => {
                failures.push(format!("no provider named \"{name}\""));
                continue;
            }
            Err(err) => {
                failures.push(err.to_string());
                continue;
            }
        };
        if is_router_provider(&definition) {
            continue;
        }
        let Ok(Some(block)) = parse_provider_credential_block(name, &definition) else {
            continue;
        };
        let subject = format!("provider {name}");
        if let CredentialResolution::Unavailable { message, .. } =
            resolve_credential(&ResolveCredentialParams {
                credential: &block,
                env,
                port,
                subject: &subject,
                cache_key: None,
                refresh: false,
            })
        {
            failures.push(message);
            credential_failure = true;
        }
    }

    if failures.is_empty() {
        Ok(sorted)
    } else {
        Err(LaunchError::Refused {
            message: format!("agent-shim: {}", failures.join("; ")),
            exit_code: if credential_failure {
                CREDENTIAL_UNAVAILABLE_EXIT
            } else {
                1
            },
        })
    }
}

/// Reads each provider's definition and valid cached catalogue models for `--settings` `/model` picker construction.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn listed_provider_catalogues(
    fs: &dyn ConfigFs,
    door_fs: Arc<dyn DoorFs>,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
    supervisor_pid_override: Option<u32>,
    is_pid_alive: &dyn Fn(u32) -> bool,
    read_only: bool,
) -> Vec<(String, Value, Vec<CatalogueModel>)> {
    let door = read_front_door_state(
        door_fs.as_ref(),
        Path::new(&paths.frontdoor_state_file),
        false,
    )
    .ok()
    .flatten();
    let recorded_pid = door.as_ref().and_then(|d| {
        if d.port.is_some() {
            d.supervisor_pid
        } else {
            None
        }
    });
    let door_pid =
        supervisor_pid_override.or_else(|| recorded_pid.filter(|&pid| is_pid_alive(pid)));
    let door_record = door_pid.and_then(|pid| {
        read_front_door_codex_record(
            door_fs.as_ref(),
            Path::new(&paths.frontdoor_dir),
            pid,
            false,
        )
        .ok()
        .flatten()
    });
    let mut catalogue_env = env.clone();
    if let Some(ref rec) = door_record {
        catalogue_env.insert("CODEX_HOME".to_owned(), rec.codex_home.clone());
    }

    let reader = TolerantReader::new(Arc::clone(&door_fs), OnUnreadable::Skip);
    let stored = StoredCatalogue::new(paths.clone(), reader.clone());

    let names = list_provider_names(fs, Path::new(&paths.providers_dir)).unwrap_or_default();
    let mut out = Vec::new();
    for name in names {
        let Ok(Some(def)) = read_provider(fs, paths, &name, &parse_url) else {
            continue;
        };
        let kind = provider_kind(&def);
        let owner = if kind == "codex"
            && let (Some(pid), Some(rec)) = (door_pid, door_record.as_ref())
        {
            Some(CatalogueOwner {
                pid,
                generation: rec.generation.clone(),
            })
        } else {
            None
        };
        let cache = stored
            .cache_text(&name, owner.as_ref())
            .ok()
            .flatten()
            .and_then(|raw| parse_catalogue_cache(Some(&raw)));

        if kind == "codex" {
            if let Some(ref c) = cache
                && c.supervisor_pid != door_pid
            {
                continue;
            }
            if door_pid.is_some() && door_record.is_none() {
                continue;
            }
            if read_only && let Some(ref c) = cache {
                let binding = stored
                    .binding_text(&name, owner.as_ref())
                    .ok()
                    .flatten()
                    .and_then(|raw| parse_catalogue_binding(Some(&raw)));
                let codex_home = catalogue_env
                    .get("CODEX_HOME")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("{home}/.codex"));
                let login_kind = def
                    .get("codex")
                    .and_then(|c| c.get("login"))
                    .and_then(Value::as_str);
                let source = if login_kind == Some("chatgpt-sign-in") {
                    paths.chatgpt_sign_in_file.clone()
                } else {
                    format!("{codex_home}/auth.json")
                };
                let revision = fs.file_revision(Path::new(&source)).ok().flatten();
                let binding_ok = binding.is_some_and(|b| {
                    revision.as_deref() == Some(b.revision.as_str())
                        && c.credential_fingerprint.as_deref() == Some(b.fingerprint.as_str())
                        && b.source == source
                });
                if !binding_ok {
                    continue;
                }
            }
            if !read_only && let Some(ref c) = cache {
                let fp = saved_catalogue_fingerprint(&def, paths, &catalogue_env, home, &reader)
                    .ok()
                    .flatten();
                if fp.is_none() || c.credential_fingerprint.as_deref() != fp.as_deref() {
                    continue;
                }
            }
        } else if kind == "http"
            && let Some(ref c) = cache
        {
            let digest = stored
                .digest_text(&name)
                .ok()
                .flatten()
                .and_then(|raw| parse_catalogue_settings(Some(&raw)));
            if !catalogue_matches_settings(digest.as_ref(), c.fetched_at, &def) {
                out.push((name, def, Vec::new()));
                continue;
            }
        }
        let models = cache.map_or_else(Vec::new, |c| c.models);
        out.push((name, def, models));
    }
    out
}

/// Convenience over [`ConfigFs`] returning every `(provider, model)` pair offered on this machine.
#[must_use]
pub fn provider_models_real(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
) -> Vec<(String, String)> {
    offered_models(paths, env, home, OnUnreadable::Skip).unwrap_or_default()
}

/// Every `<provider>/<model>` ref the defined providers offer, for a request the front door routes by them.
///
/// # Errors
///
/// Returns the fault of a read that failed for the moment, or of a providers directory that cannot be read, so the targets a request is routed by never narrow silently.
pub fn offered_target_refs(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
) -> Result<Vec<String>, LocalStateFault> {
    Ok(
        offered_models(paths, env, home, OnUnreadable::RaiseTransient)?
            .into_iter()
            .map(|(provider, model)| format!("{provider}/{model}"))
            .collect(),
    )
}

/// Every `(provider, model)` pair offered on this machine. A stored file that cannot be read is skipped or raised as `on_unreadable` says.
fn offered_models(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
    on_unreadable: OnUnreadable,
) -> Result<Vec<(String, String)>, LocalStateFault> {
    let raises = on_unreadable != OnUnreadable::Skip;
    let unread = |error: UnreadableCatalogueError| match error.code {
        Some(code) => LocalStateFault::Transient(code),
        None => LocalStateFault::Config(error.fault),
    };
    let door_fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let cfg_fs = DoorConfigFs(Arc::clone(&door_fs));
    let reader = TolerantReader::new(Arc::clone(&door_fs), on_unreadable);
    let files = StoredCatalogue::new(paths.clone(), reader.clone());

    let door = read_front_door_state(
        door_fs.as_ref(),
        Path::new(&paths.frontdoor_state_file),
        raises,
    )
    .map_err(|error| LocalStateFault::from_io(&error))
    .or_else(|fault| if raises { Err(fault) } else { Ok(None) })?;
    let recorded_pid = door.as_ref().and_then(|d| {
        if d.port.is_some() {
            d.supervisor_pid
        } else {
            None
        }
    });
    let supervisor_pid = recorded_pid.filter(|&pid| real_is_process_alive(pid));
    let door_record = match supervisor_pid {
        Some(pid) => read_front_door_codex_record(
            door_fs.as_ref(),
            Path::new(&paths.frontdoor_dir),
            pid,
            raises,
        )
        .map_err(|error| LocalStateFault::from_io(&error))
        .or_else(|fault| if raises { Err(fault) } else { Ok(None) })?,
        None => None,
    };
    let mut codex_env = env.clone();
    if let Some(ref rec) = door_record {
        codex_env.insert("CODEX_HOME".to_owned(), rec.codex_home.clone());
    }

    let entries = list_providers(&cfg_fs, paths, &parse_url, &mut |name, message| {
        eprintln!("agent-shim: providers/{name}.json is invalid and was skipped: {message}");
    })
    .map_err(|error| LocalStateFault::from_config_error(&error))
    .or_else(|fault| if raises { Err(fault) } else { Ok(Vec::new()) })?;
    let mut models = Vec::new();
    for entry in entries {
        let kind = provider_kind(&entry.provider);
        if kind == "codex" && supervisor_pid.is_some() && door_record.is_none() {
            continue;
        }
        let owner = match (supervisor_pid, door_record.as_ref()) {
            (Some(pid), Some(rec)) if kind == "codex" => Some(CatalogueOwner {
                pid,
                generation: rec.generation.clone(),
            }),
            _ => None,
        };
        let stored = files
            .cache_text(&entry.name, owner.as_ref())
            .map_err(unread)?
            .and_then(|raw| parse_catalogue_cache(Some(&raw)));
        let catalogue = match stored {
            Some(c) if kind == "http" => {
                let digest = files
                    .digest_text(&entry.name)
                    .map_err(unread)?
                    .and_then(|raw| parse_catalogue_settings(Some(&raw)));
                if catalogue_matches_settings(digest.as_ref(), c.fetched_at, &entry.provider) {
                    Some(c)
                } else {
                    None
                }
            }
            other => other,
        };
        if kind == "codex" {
            if let Some(ref c) = catalogue
                && c.supervisor_pid != supervisor_pid
            {
                continue;
            }
            let fp = match saved_catalogue_fingerprint(
                &entry.provider,
                paths,
                &codex_env,
                home,
                &reader,
            ) {
                Ok(fp) => fp,
                Err(FingerprintError::Unreadable(error)) => return Err(unread(error)),
                // A login no request can use offers nothing, and no other provider is affected.
                Err(FingerprintError::Invalid(_)) => continue,
            };
            if fp.is_none()
                || catalogue
                    .as_ref()
                    .and_then(|c| c.credential_fingerprint.as_deref())
                    != fp.as_deref()
            {
                continue;
            }
        }
        let cat_models = catalogue.as_ref().map(|c| c.models.as_slice());
        for row in provider_model_rows(&entry.provider, cat_models) {
            models.push((entry.name.clone(), row.model));
        }
    }
    Ok(models)
}

/// Convenience over [`ConfigFs`] returning every `<provider>/<model>` ref offered on this machine.
#[must_use]
pub fn target_refs_real(
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    home: &str,
) -> Vec<String> {
    provider_models_real(paths, env, home)
        .into_iter()
        .map(|(provider, model)| format!("{provider}/{model}"))
        .collect()
}

/// Builds the `--settings` JSON string for Claude's `/model` picker from resolved `models`
/// and cached provider catalogues.
#[must_use]
pub fn build_model_picker_settings(
    models: Option<&Value>,
    listed_providers: &[(String, Value, Vec<CatalogueModel>)],
    replace_built_in_options: bool,
) -> Option<String> {
    let empty_obj = Value::Object(Map::new());
    let models_val = models.unwrap_or(&empty_obj);
    let borrowed: Vec<(&str, &Value, &[CatalogueModel])> = listed_providers
        .iter()
        .map(|(n, def, cats)| (n.as_str(), def, cats.as_slice()))
        .collect();
    let rows = routed_model_rows(models_val, &borrowed);
    model_picker_settings_from_rows(&rows, replace_built_in_options)
}
