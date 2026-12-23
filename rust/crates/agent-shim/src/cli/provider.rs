//! CLI handlers for `agent-shim provider <add|set|list|show|models|remove|rename|unalias>`
//! matching `src/providers.ts`, `src/providerAliases.ts`, `src/providerRename.ts`,
//! and `src/realCatalogueRefresh.ts`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_shim_core::antigravity_core::translate::{AntigravityEffort, resolve_antigravity_config};
use agent_shim_core::check_report::{display_base_url, provider_connect_timeout_ms};
use agent_shim_core::codex_core::translate::{CodexEffort, resolve_codex_config};
use agent_shim_core::config_parse::Parsed as ParsedShape;
use agent_shim_core::config_shapes::provider_result;
use agent_shim_core::config_store::{ConfigStoreError, in_order_of};
use agent_shim_core::credentials::cache::{
    CacheMergeOutcome, CredentialCacheConfig, CredentialCachePort as _, CredentialCacheStore,
    effective_store,
};
use agent_shim_core::credentials::{describe_credential, summarise_credential};
use agent_shim_core::iso_time::iso_of;
use agent_shim_core::launcher_core::catalogue::{
    CatalogueModel, catalogue_binding_path, catalogue_cache_path, catalogue_matches_settings,
    catalogue_settings_path, filter_catalogue, parse_catalogue_cache, parse_catalogue_settings,
};
use agent_shim_core::launcher_core::model_picker::provider_model_rows;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::provider_cache_key;
use agent_shim_core::stores::providers::{
    add_provider, aliases_of, describe_provider_endpoint, list_providers, provider_exists,
    read_provider, read_provider_aliases, remove_provider, remove_provider_alias, rename_provider,
    update_provider,
};
use agent_shim_core::usage::store::{list_usage_snapshots, snapshot_path};
use agent_shim_door::codex::{
    CodexAuthFs, CodexAuthStore, CodexCliAuthPorts, CodexCliAuthStore, DoorCodexAuthFs,
    PooledUpstreamFetch, SiwcPorts, SiwcStore, UpstreamFetch,
};
use agent_shim_door::keepers::{
    CatalogueFetch, CatalogueOwner, OnUnreadable, RefreshCatalogueDeps, StoredCatalogue,
    TolerantReader, UpstreamCatalogueFetch, refresh_provider_catalogue,
    saved_catalogue_fingerprint,
};
use agent_shim_door::provider_route::{
    AsyncCredentialPort, RealAsyncCredentialPort, SharedCredentialResolver, parse_credential_block,
};
use agent_shim_door::real_port::{real_is_process_running, run_async_sync};
use agent_shim_door::state::{
    DoorFs, RealDoorFs, read_front_door_codex_record, read_front_door_state,
};
use agent_shim_host::parse_url;
use agent_shim_net::dial::{DoorDialer, SourcePortRange};
use agent_shim_net::dns::{DnsConfig, DoorLookup};
use agent_shim_net::http_client::PooledHttpClient;
use serde_json::{Map, Value, json};

use crate::launcher::real_ports::{
    CommandRunOptions, RealConfigFs, RealCredentialCachePort, RealRunPort, next_token,
    now_epoch_ms, resolve_home_dir,
};
use crate::parse::Parsed;

use super::error::{CliError, EXIT_USAGE};
use super::format::{
    CliContext, MutationAction, MutationReport, confirm_removal, print_json, report_mutation,
};
use super::parsers::{
    CredentialCacheOpts, cache_change, is_time_zone, ordered_string_pairs, parse_credential_source,
    parse_duration_option, parse_value,
};

/// What a command that needs a provider that is not defined says.
pub(crate) fn provider_not_found(name: &str) -> CliError {
    CliError::Failure(format!(
        "No provider named \"{name}\". Run `agent-shim provider add {name}` first."
    ))
}

const CLAUDE_TIERS: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

const CREDENTIAL_FLAGS: &str = "--credential <source>";

/// Executes `agent-shim provider <verb>` commands.
///
/// # Errors
///
/// Returns [`CliError`] on invalid options, missing providers, catalogue failures, or IO faults.
pub fn handle_provider(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let verb = parsed.path.get(2).copied().unwrap_or("");
    match verb {
        "add" => cmd_add(parsed, ctx),
        "set" => cmd_set(parsed, ctx),
        "list" => cmd_list(parsed, ctx),
        "show" => cmd_show(parsed, ctx),
        "models" => cmd_models(parsed, ctx),
        "remove" => cmd_remove(parsed, ctx),
        "rename" => cmd_rename(parsed, ctx),
        "unalias" => cmd_unalias(parsed, ctx),
        _ => Err(CliError::Usage(format!(
            "Unknown provider subcommand \"{verb}\"."
        ))),
    }
}

fn pid() -> u32 {
    std::process::id()
}

fn provider_kind(provider: &Value) -> &str {
    provider
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("http")
}

fn to_provider_view(
    name: &str,
    provider: &Value,
    former_names: &[String],
    redact_url: bool,
) -> Value {
    let kind = provider_kind(provider);
    let mut obj = Map::new();
    obj.insert("name".to_owned(), Value::String(name.to_owned()));
    if !former_names.is_empty() {
        obj.insert(
            "formerNames".to_owned(),
            Value::Array(former_names.iter().cloned().map(Value::String).collect()),
        );
    }
    obj.insert("kind".to_owned(), Value::String(kind.to_owned()));
    if let Some(dn) = provider.get("displayName") {
        obj.insert("displayName".to_owned(), dn.clone());
    }
    match kind {
        "codex" => {
            if let Some(codex) = provider.get("codex") {
                obj.insert("codex".to_owned(), codex.clone());
            }
        }
        "antigravity" => {
            if let Some(ag) = provider.get("antigravity") {
                obj.insert("antigravity".to_owned(), ag.clone());
            }
        }
        "router" => {}
        _ => {
            if let Some(raw_url) = provider.get("baseUrl").and_then(Value::as_str) {
                let shown = if redact_url {
                    display_base_url(raw_url)
                } else {
                    raw_url.to_owned()
                };
                obj.insert("baseUrl".to_owned(), Value::String(shown));
            }
            if let Some(timeout) = provider.get("connectTimeoutMs") {
                obj.insert("connectTimeoutMs".to_owned(), timeout.clone());
            }
            if let Some(st) = provider.get("serverTools") {
                obj.insert("serverTools".to_owned(), st.clone());
            }
            if let Some(tr) = provider.get("toolReferences") {
                obj.insert("toolReferences".to_owned(), tr.clone());
            }
        }
    }
    if kind != "router" {
        if let Some(cred_val) = provider.get("credential")
            && let Some(block) = parse_credential_block(cred_val)
        {
            obj.insert(
                "credential".to_owned(),
                summarise_credential(&block).to_json(),
            );
        }
        if let Some(env) = provider.get("env") {
            obj.insert("env".to_owned(), env.clone());
        }
        if let Some(pm) = provider.get("pickerModels") {
            obj.insert("pickerModels".to_owned(), pm.clone());
        }
    }
    if kind == "http"
        && let Some(cat) = provider.get("catalogue")
    {
        obj.insert("catalogue".to_owned(), cat.clone());
    }
    Value::Object(obj)
}

/// The path under `at` of each issue, which a part of a document is reported at: an issue outside the part is reported at the part itself.
fn fragment_issues(parsed: &ParsedShape, at: &[&str]) -> String {
    let Err(issues) = parsed else {
        return String::new();
    };
    issues
        .iter()
        .map(|issue| {
            let inside = at
                .iter()
                .enumerate()
                .all(|(position, step)| issue.path.get(position).is_some_and(|key| key == step));
            let path = if inside {
                issue.path[at.len()..].join(".")
            } else {
                String::new()
            };
            format!("{path}: {}", issue.message)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// `part` as the provider's own schema reads it inside the smallest valid provider that holds it at `at` (`fragment`): the part as read, or the issues found in it, each at its path inside the part.
fn read_fragment(whole: &Value, at: &[&str]) -> Result<Value, String> {
    let parsed = provider_result(whole, &parse_url);
    match &parsed {
        Ok(value) => {
            // The part comes back with its fields in the order it was written in.
            let ordered = in_order_of(whole, value.clone());
            let mut cursor = &ordered;
            for step in at {
                cursor = match cursor {
                    Value::Array(items) => step.parse::<usize>().ok().and_then(|i| items.get(i)),
                    other => other.get(step),
                }
                .unwrap_or(&Value::Null);
            }
            Ok(cursor.clone())
        }
        Err(_) => Err(fragment_issues(&parsed, at)),
    }
}

const FRAGMENT_NAME: &str = "fragment";

fn fragment_credential() -> Value {
    json!({ "sources": [{ "env": "AGENT_SHIM_FRAGMENT" }] })
}

fn pairs_of(
    parsed: &Parsed,
    attr: &str,
    flags: &str,
) -> Result<Option<Vec<(String, String)>>, CliError> {
    parsed
        .str_list(attr)
        .map(|values| ordered_string_pairs(flags, values))
        .transpose()
}

fn codex_config_from_options(parsed: &Parsed) -> Result<Option<Value>, CliError> {
    let default_model = parsed.str_opt("codexDefaultModel");
    let models = pairs_of(parsed, "codexModel", "--codex-model <tier=model>")?;
    let effort = parsed.str_opt("codexEffort");
    let login = parsed.str_opt("codexLogin");
    if default_model.is_none() && models.is_none() && effort.is_none() && login.is_none() {
        return Ok(None);
    }
    let mut candidate = Map::new();
    if let Some(dm) = default_model {
        candidate.insert("defaultModel".to_owned(), Value::String(dm.to_owned()));
    }
    if let Some(pairs) = models {
        candidate.insert(
            "models".to_owned(),
            Value::Object(
                pairs
                    .into_iter()
                    .map(|(tier, model)| (tier, Value::String(model)))
                    .collect(),
            ),
        );
    }
    if let Some(ef) = effort {
        candidate.insert("effort".to_owned(), Value::String(ef.to_owned()));
    }
    if let Some(lg) = login {
        candidate.insert("login".to_owned(), Value::String(lg.to_owned()));
    }
    let whole = json!({
        "kind": "codex",
        "displayName": FRAGMENT_NAME,
        "credential": fragment_credential(),
        "codex": Value::Object(candidate),
    });
    read_fragment(&whole, &["codex"])
        .map(Some)
        .map_err(|issues| CliError::Usage(format!("Invalid codex settings: {issues}")))
}

fn antigravity_config_from_options(parsed: &Parsed) -> Result<Option<Value>, CliError> {
    let mode = parsed.str_opt("antigravityMode");
    let default_model = parsed.str_opt("antigravityDefaultModel");
    let models = pairs_of(
        parsed,
        "antigravityModel",
        "--antigravity-model <tier=model>",
    )?;
    let effort = parsed.str_opt("antigravityEffort");
    let degrade = parsed.tri_bool("antigravityDegradeDownTiers");
    let endpoint = parsed.str_opt("antigravityEndpoint");
    let project_id = parsed.str_opt("antigravityProjectId");
    let location = parsed.str_opt("antigravityLocation");
    let command = parsed.str_list("antigravityCommand");
    let socket = parsed.str_opt("antigravitySocket");

    if mode.is_none()
        && default_model.is_none()
        && models.is_none()
        && effort.is_none()
        && degrade.is_none()
        && endpoint.is_none()
        && project_id.is_none()
        && location.is_none()
        && command.is_none()
        && socket.is_none()
    {
        return Ok(None);
    }

    let mut candidate = Map::new();
    if let Some(m) = mode {
        candidate.insert("mode".to_owned(), Value::String(m.to_owned()));
    }
    if let Some(dm) = default_model {
        candidate.insert("defaultModel".to_owned(), Value::String(dm.to_owned()));
    }
    if let Some(pairs) = models {
        let entries: Map<String, Value> = pairs
            .into_iter()
            .map(|(name, target)| {
                let value = if target.contains(',') {
                    Value::Array(
                        target
                            .split(',')
                            .map(|part| Value::String(part.to_owned()))
                            .collect(),
                    )
                } else {
                    Value::String(target)
                };
                (name, value)
            })
            .collect();
        candidate.insert("models".to_owned(), Value::Object(entries));
    }
    if let Some(ef) = effort {
        candidate.insert("effort".to_owned(), Value::String(ef.to_owned()));
    }
    if let Some(deg) = degrade {
        candidate.insert("degradeDownTiers".to_owned(), Value::Bool(deg));
    }
    if endpoint.is_some() || project_id.is_some() || location.is_some() {
        let mut cloud = Map::new();
        if let Some(ep) = endpoint {
            cloud.insert("endpoint".to_owned(), Value::String(ep.to_owned()));
        }
        if let Some(pid_str) = project_id {
            cloud.insert("projectId".to_owned(), Value::String(pid_str.to_owned()));
        }
        if let Some(loc) = location {
            cloud.insert("location".to_owned(), Value::String(loc.to_owned()));
        }
        candidate.insert("cloud".to_owned(), Value::Object(cloud));
    }
    if command.is_some() || socket.is_some() {
        let mut local = Map::new();
        if let Some(cmd) = command {
            local.insert(
                "command".to_owned(),
                Value::Array(cmd.iter().cloned().map(Value::String).collect()),
            );
        }
        if let Some(sock) = socket {
            local.insert("socketPath".to_owned(), Value::String(sock.to_owned()));
        }
        candidate.insert("local".to_owned(), Value::Object(local));
    }
    let whole = json!({
        "kind": "antigravity",
        "displayName": FRAGMENT_NAME,
        "credential": fragment_credential(),
        "antigravity": Value::Object(candidate),
    });
    read_fragment(&whole, &["antigravity"])
        .map(Some)
        .map_err(|issues| CliError::Usage(format!("Invalid antigravity settings: {issues}")))
}

/// The picker entries `--picker-model <model=tier>` describes. A tier that is not one of the four is refused by the schema, which names it.
fn picker_models_from_pairs(pairs: &[(String, String)]) -> Result<Value, CliError> {
    let mut items = Vec::with_capacity(pairs.len());
    for (model, tier) in pairs {
        let whole = json!({
            "kind": "codex",
            "displayName": FRAGMENT_NAME,
            "credential": fragment_credential(),
            "pickerModels": [{ "model": model, "tier": tier }],
        });
        let entry = read_fragment(&whole, &["pickerModels", "0"]).map_err(|issues| {
            CliError::Usage(format!("Invalid --picker-model {model}={tier}: {issues}"))
        })?;
        items.push(entry);
    }
    Ok(Value::Array(items))
}

const ENV_FLAGS: &str = "--env <KEY=VALUE>";
const PICKER_FLAGS: &str = "--picker-model <model=tier>";

/// Each `--credential` occurrence read as a credential source, the first refused one reported as Commander reports it.
fn credential_sources(values: &[String]) -> Result<Vec<Value>, CliError> {
    values
        .iter()
        .map(|spec| parse_value(CREDENTIAL_FLAGS, spec, parse_credential_source))
        .collect()
}

fn env_object(pairs: Vec<(String, String)>) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect(),
    )
}

fn has_catalogue_options(parsed: &Parsed) -> bool {
    parsed.str_opt("catalogueTier").is_some()
        || parsed.str_list("catalogueInclude").is_some()
        || parsed.str_list("catalogueExclude").is_some()
        || parsed.str_opt("catalogueUrl").is_some()
}

/// The catalogue setting the options describe laid over `existing`: a field given replaces that field, and the lists replace whole. `None` when no catalogue option was given.
fn catalogue_from_options(
    parsed: &Parsed,
    existing: Option<&Value>,
) -> Result<Option<Value>, CliError> {
    if !has_catalogue_options(parsed) {
        return Ok(None);
    }
    let mut obj = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(tier) = parsed.str_opt("catalogueTier") {
        obj.insert("tier".to_owned(), Value::String(tier.to_owned()));
    }
    if let Some(inc) = parsed.str_list("catalogueInclude") {
        obj.insert(
            "include".to_owned(),
            Value::Array(inc.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(exc) = parsed.str_list("catalogueExclude") {
        obj.insert(
            "exclude".to_owned(),
            Value::Array(exc.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(url) = parsed.str_opt("catalogueUrl") {
        obj.insert("url".to_owned(), Value::String(url.to_owned()));
    }
    let whole = json!({
        "displayName": FRAGMENT_NAME,
        "baseUrl": "https://example.com",
        "credential": fragment_credential(),
        "catalogue": Value::Object(obj),
    });
    read_fragment(&whole, &["catalogue"])
        .map(Some)
        .map_err(|issues| {
            CliError::Usage(format!(
                "Invalid catalogue settings: {issues}. Name the Claude tier its models borrow with --catalogue-tier."
            ))
        })
}

/// `--connect-timeout` as a number of milliseconds: a duration such as `3s`, read as the option's parser reads it.
fn connect_timeout_json(raw: &str) -> Result<Value, CliError> {
    let ms = parse_value("--connect-timeout <duration>", raw, parse_duration_option)?;
    #[allow(clippy::cast_possible_truncation)]
    Ok(if ms.fract() == 0.0 && ms.abs() < 9.0e15 {
        json!(ms as i64)
    } else {
        json!(ms)
    })
}

fn cmd_add(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let display_name = parsed
        .str_opt("displayName")
        .ok_or_else(|| CliError::Usage("Missing required option --display-name.".to_owned()))?;
    let raw_sources = parsed
        .str_list("credential")
        .ok_or_else(|| CliError::Usage("Missing required option --credential.".to_owned()))?;

    let sources = credential_sources(raw_sources)?;
    let connect_timeout = parsed
        .str_opt("connectTimeout")
        .map(connect_timeout_json)
        .transpose()?;
    let env_pairs = pairs_of(parsed, "env", ENV_FLAGS)?;
    let picker_pairs = pairs_of(parsed, "pickerModel", PICKER_FLAGS)?;
    let codex = codex_config_from_options(parsed)?;
    let antigravity = antigravity_config_from_options(parsed)?;
    let catalogue = catalogue_from_options(parsed, None)?;

    let mut input = Map::new();
    if let Some(kind) = parsed.str_opt("kind") {
        input.insert("kind".to_owned(), Value::String(kind.to_owned()));
    }
    input.insert(
        "displayName".to_owned(),
        Value::String(display_name.to_owned()),
    );
    if let Some(base_url) = parsed.str_opt("baseUrl") {
        input.insert("baseUrl".to_owned(), Value::String(base_url.to_owned()));
    }
    if let Some(timeout) = connect_timeout {
        input.insert("connectTimeoutMs".to_owned(), timeout);
    }
    input.insert("sources".to_owned(), Value::Array(sources));
    if let Some(target) = parsed.str_opt("credentialTarget") {
        input.insert("target".to_owned(), Value::String(target.to_owned()));
    }
    if let Some(pairs) = env_pairs {
        input.insert("env".to_owned(), env_object(pairs));
    }
    if let Some(pairs) = picker_pairs {
        input.insert("pickerModels".to_owned(), picker_models_from_pairs(&pairs)?);
    }
    if let Some(cat) = catalogue {
        input.insert("catalogue".to_owned(), cat);
    }
    if let Some(st) = parsed.str_opt("serverTools") {
        input.insert("serverTools".to_owned(), Value::String(st.to_owned()));
    }
    if let Some(tr) = parsed.str_opt("toolReferences") {
        input.insert("toolReferences".to_owned(), Value::String(tr.to_owned()));
    }
    if let Some(c) = codex {
        input.insert("codex".to_owned(), c);
    }
    if let Some(ag) = antigravity {
        input.insert("antigravity".to_owned(), ag);
    }

    let created = add_provider(
        &RealConfigFs,
        &ctx.paths,
        name,
        &Value::Object(input),
        &parse_url,
        pid(),
        &next_token(),
    )?;

    let aliases = read_provider_aliases(&RealConfigFs, &ctx.paths).unwrap_or_default();
    let former = aliases_of(&aliases, name);
    let view = to_provider_view(name, &created, &former, true);

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Created,
            kind: "provider",
            name: name.to_owned(),
            value: Some(view),
            removed: None,
        },
        |io| {
            let endpoint = describe_provider_endpoint(&created);
            let cred_suffix = if provider_kind(&created) == "router" {
                String::new()
            } else if let Some(block) = created.get("credential").and_then(parse_credential_block) {
                format!(", credential {}", describe_credential(&block))
            } else {
                String::new()
            };
            io.out_line(&format!(
                "Created provider \"{name}\" ({endpoint}{cred_suffix})."
            ));
        },
    );
    Ok(())
}

fn existing_provider_cache(provider: &Value) -> Option<CredentialCacheConfig> {
    if provider_kind(provider) == "router" {
        return None;
    }
    let cache_obj = provider.get("credential")?.get("cache")?.as_object()?;
    let ttl = cache_obj
        .get("ttl")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let store = match cache_obj.get("store").and_then(Value::as_str) {
        Some("file") => Some(CredentialCacheStore::File),
        Some("keychain") => Some(CredentialCacheStore::Keychain),
        _ => None,
    };
    Some(CredentialCacheConfig { ttl, store })
}

fn cmd_set(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    if !parsed.has_any_explicit_except(&["json"]) {
        return Err(CliError::Usage(
            "Nothing to change: pass --display-name, --base-url, --connect-timeout, --unset-connect-timeout, --credential, --credential-target, a --credential-cache option, --env, --unset-env, --picker-model, --unset-picker-model, a --catalogue option, --unset-catalogue, --server-tools, --tool-references, or codex/antigravity settings.".to_owned(),
        ));
    }

    let credential_sources = parsed
        .str_list("credential")
        .map(credential_sources)
        .transpose()?;
    let connect_timeout = parsed
        .str_opt("connectTimeout")
        .map(connect_timeout_json)
        .transpose()?;
    let env_pairs = pairs_of(parsed, "env", ENV_FLAGS)?;
    let picker_pairs = pairs_of(parsed, "pickerModel", PICKER_FLAGS)?;
    let unset_ct = parsed.flag("unsetConnectTimeout");
    let ct_raw = parsed.str_opt("connectTimeout");
    if unset_ct && ct_raw.is_some() {
        return Err(CliError::Usage(
            "--unset-connect-timeout cannot be combined with --connect-timeout.".to_owned(),
        ));
    }
    let unset_cat = parsed.flag("unsetCatalogue");
    if unset_cat && has_catalogue_options(parsed) {
        return Err(CliError::Usage(
            "--unset-catalogue cannot be combined with another --catalogue option.".to_owned(),
        ));
    }

    let codex = codex_config_from_options(parsed)?;
    let antigravity = antigravity_config_from_options(parsed)?;
    let existing = read_provider(&RealConfigFs, &ctx.paths, name, &parse_url)?;
    let cache_opts = CredentialCacheOpts {
        ttl: parsed.str_opt("credentialCacheTtl").map(str::to_owned),
        store: parsed.str_opt("credentialCacheStore").map(str::to_owned),
        enabled: parsed.tri_bool("credentialCache"),
    };
    let has_cache_opts =
        cache_opts.ttl.is_some() || cache_opts.store.is_some() || cache_opts.enabled.is_some();
    let cache_patch = if has_cache_opts {
        let existing_cache = existing.as_ref().and_then(existing_provider_cache);
        // Commander has already refused a bad store, and a bad ttl is thrown from the action as an `InvalidArgumentError` it never prints.
        let outcome = cache_change(&cache_opts, existing_cache.as_ref())
            .map_err(|_| CliError::SilentExit(EXIT_USAGE))?;
        match outcome {
            CacheMergeOutcome::Unchanged => None,
            CacheMergeOutcome::Remove => Some(Value::Bool(false)),
            CacheMergeOutcome::Set(cfg) => Some(cfg.to_json()),
        }
    } else {
        None
    };

    let existing_cat = existing
        .as_ref()
        .filter(|p| provider_kind(p) == "http")
        .and_then(|p| p.get("catalogue"));
    let catalogue_val = if unset_cat {
        Some(Value::Bool(false))
    } else {
        catalogue_from_options(parsed, existing_cat)?
    };

    let mut input = Map::new();
    if let Some(c) = codex {
        input.insert("codex".to_owned(), c);
    }
    if let Some(ag) = antigravity {
        input.insert("antigravity".to_owned(), ag);
    }
    if let Some(cache) = cache_patch {
        input.insert("cache".to_owned(), cache);
    }
    if let Some(dn) = parsed.str_opt("displayName") {
        input.insert("displayName".to_owned(), Value::String(dn.to_owned()));
    }
    if let Some(url) = parsed.str_opt("baseUrl") {
        input.insert("baseUrl".to_owned(), Value::String(url.to_owned()));
    }
    if unset_ct {
        input.insert("connectTimeoutMs".to_owned(), Value::Bool(false));
    } else if let Some(timeout) = connect_timeout {
        input.insert("connectTimeoutMs".to_owned(), timeout);
    }
    if let Some(sources) = credential_sources {
        input.insert("sources".to_owned(), Value::Array(sources));
    }
    if let Some(target) = parsed.str_opt("credentialTarget") {
        input.insert("target".to_owned(), Value::String(target.to_owned()));
    }
    if let Some(pairs) = env_pairs {
        input.insert("env".to_owned(), env_object(pairs));
    }
    if let Some(unset_env) = parsed.str_list("unsetEnv") {
        input.insert(
            "unsetEnv".to_owned(),
            Value::Array(unset_env.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(pairs) = picker_pairs {
        input.insert("pickerModels".to_owned(), picker_models_from_pairs(&pairs)?);
    }
    if let Some(unset_pm) = parsed.str_list("unsetPickerModel") {
        input.insert(
            "unsetPickerModels".to_owned(),
            Value::Array(unset_pm.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(cat) = catalogue_val {
        input.insert("catalogue".to_owned(), cat);
    }
    if let Some(st) = parsed.str_opt("serverTools") {
        input.insert("serverTools".to_owned(), Value::String(st.to_owned()));
    }
    if let Some(tr) = parsed.str_opt("toolReferences") {
        input.insert("toolReferences".to_owned(), Value::String(tr.to_owned()));
    }

    let updated = update_provider(
        &RealConfigFs,
        &ctx.paths,
        name,
        &Value::Object(input),
        &parse_url,
        pid(),
        &next_token(),
    )?;

    let aliases = read_provider_aliases(&RealConfigFs, &ctx.paths).unwrap_or_default();
    let former = aliases_of(&aliases, name);
    let view = to_provider_view(name, &updated, &former, true);

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Updated,
            kind: "provider",
            name: name.to_owned(),
            value: Some(view),
            removed: None,
        },
        |io| {
            let endpoint = describe_provider_endpoint(&updated);
            let cred_suffix = if provider_kind(&updated) == "router" {
                String::new()
            } else if let Some(block) = updated.get("credential").and_then(parse_credential_block) {
                format!(", credential {}", describe_credential(&block))
            } else {
                String::new()
            };
            io.out_line(&format!(
                "Updated provider \"{name}\" ({endpoint}{cred_suffix})."
            ));
        },
    );
    Ok(())
}

fn cmd_list(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let io = &mut ctx.io;
    let entries = list_providers(
        &RealConfigFs,
        &ctx.paths,
        &parse_url,
        &mut |name, message| {
            io.err_line(&format!(
                "agent-shim: providers/{name}.json is invalid and was skipped: {message}"
            ));
        },
    )?;
    let aliases = read_provider_aliases(&RealConfigFs, &ctx.paths)?;
    if json_out {
        let views: Vec<Value> = entries
            .iter()
            .map(|e| to_provider_view(&e.name, &e.provider, &aliases_of(&aliases, &e.name), true))
            .collect();
        print_json(&mut ctx.io, &Value::Array(views));
        return Ok(());
    }
    if entries.is_empty() {
        ctx.io
            .out_line("No providers yet. Run `agent-shim provider add <name>` to create one.");
        return Ok(());
    }
    for entry in &entries {
        let display_name = entry
            .provider
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let endpoint = describe_provider_endpoint(&entry.provider);
        let formerly = aliases_of(&aliases, &entry.name);
        let suffix = if formerly.is_empty() {
            String::new()
        } else {
            format!(", formerly {}", formerly.join(", "))
        };
        ctx.io.out_line(&format!(
            "  {} ({display_name}, {endpoint}){suffix}",
            entry.name
        ));
    }
    Ok(())
}

const fn antigravity_effort_str(effort: AntigravityEffort) -> &'static str {
    match effort {
        AntigravityEffort::None => "none",
        AntigravityEffort::Low => "low",
        AntigravityEffort::Medium => "medium",
        AntigravityEffort::High => "high",
        AntigravityEffort::Xhigh => "xhigh",
        AntigravityEffort::Max => "max",
    }
}

fn cmd_show(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let found = read_provider(&RealConfigFs, &ctx.paths, name, &parse_url)?
        .ok_or_else(|| provider_not_found(name))?;
    let aliases = read_provider_aliases(&RealConfigFs, &ctx.paths)?;
    let former_names = aliases_of(&aliases, name);
    if json_out {
        print_json(
            &mut ctx.io,
            &to_provider_view(name, &found, &former_names, false),
        );
        return Ok(());
    }

    let kind = provider_kind(&found);
    let display_name = found
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or("");
    ctx.io.out_line(&format!("Provider: {name}"));
    if !former_names.is_empty() {
        ctx.io
            .out_line(&format!("Former names: {}", former_names.join(", ")));
    }
    ctx.io.out_line(&format!("Display name: {display_name}"));
    ctx.io.out_line(&format!("Kind: {kind}"));

    match kind {
        "codex" => {
            let cfg = resolve_codex_config(found.get("codex"));
            let tiers: Vec<String> = CLAUDE_TIERS
                .iter()
                .map(|tier| format!("{tier}={}", cfg.models.for_tier(tier).unwrap_or("")))
                .collect();
            ctx.io.out_line(&format!(
                "Codex models: {}, otherwise {}",
                tiers.join(", "),
                cfg.default_model
            ));
            ctx.io.out_line(&format!(
                "Codex effort: {}",
                CodexEffort::as_str(cfg.effort)
            ));
            ctx.io
                .out_line(&format!("Codex login: {}", cfg.login.as_str()));
        }
        "antigravity" => {
            let cfg = resolve_antigravity_config(found.get("antigravity"));
            let tiers: Vec<String> = CLAUDE_TIERS
                .iter()
                .map(|tier| format!("{tier}={}", cfg.models.for_tier(tier).join(" > ")))
                .collect();
            ctx.io
                .out_line(&format!("Antigravity mode: {}", cfg.mode.as_str()));
            ctx.io.out_line(&format!(
                "Antigravity models: {}, otherwise {}",
                tiers.join(", "),
                cfg.default_model
            ));
            if !cfg.aliases.is_empty() {
                let alias_items: Vec<String> = cfg
                    .aliases
                    .iter()
                    .map(|(k, v)| format!("{k}={}", v.join(" > ")))
                    .collect();
                ctx.io
                    .out_line(&format!("Antigravity aliases: {}", alias_items.join(", ")));
            }
            ctx.io.out_line(&format!(
                "Antigravity effort: {}",
                antigravity_effort_str(cfg.effort)
            ));
            ctx.io.out_line(&format!(
                "Antigravity degrade down tiers: {}",
                if cfg.degrade_down_tiers { "on" } else { "off" }
            ));
            ctx.io
                .out_line(&format!("Endpoint: {}", describe_provider_endpoint(&found)));
        }
        "router" => {}
        _ => {
            let raw_url = found.get("baseUrl").and_then(Value::as_str).unwrap_or("");
            ctx.io
                .out_line(&format!("Base URL: {}", display_base_url(raw_url)));
            let timeout = provider_connect_timeout_ms(&found);
            let default_note = if found.get("connectTimeoutMs").is_none() {
                " (the default)"
            } else {
                ""
            };
            ctx.io
                .out_line(&format!("Connect timeout: {timeout}ms{default_note}"));
        }
    }

    if kind != "router" {
        if let Some(block) = found.get("credential").and_then(parse_credential_block) {
            ctx.io
                .out_line(&format!("Credential: {}", describe_credential(&block)));
        }
        let env_str = found
            .get("env")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
            .map(|m| {
                m.iter()
                    .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|| "(none)".to_owned());
        ctx.io.out_line(&format!("Environment: {env_str}"));
        if let Some(pm) = found.get("pickerModels").and_then(Value::as_array) {
            let items: Vec<String> = pm
                .iter()
                .filter_map(|entry| {
                    let m = entry.get("model")?.as_str()?;
                    let t = entry.get("tier")?.as_str()?;
                    Some(format!("{m} ({t})"))
                })
                .collect();
            ctx.io
                .out_line(&format!("Picker models: {}", items.join(", ")));
        }
    }
    if kind == "http" {
        if let Some(st) = found.get("serverTools").and_then(Value::as_str) {
            ctx.io.out_line(&format!("Server tools: {st}"));
        }
        if let Some(tr) = found.get("toolReferences").and_then(Value::as_str) {
            ctx.io.out_line(&format!("Tool references: {tr}"));
        }
        if let Some(cat) = found.get("catalogue").and_then(Value::as_object) {
            let tier = cat.get("tier").and_then(Value::as_str).unwrap_or("");
            let inc = cat
                .get("include")
                .and_then(Value::as_array)
                .map(|a| {
                    format!(
                        ", include {}",
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                })
                .unwrap_or_default();
            let exc = cat
                .get("exclude")
                .and_then(Value::as_array)
                .map(|a| {
                    format!(
                        ", exclude {}",
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                })
                .unwrap_or_default();
            let url = cat
                .get("url")
                .and_then(Value::as_str)
                .map(|u| format!(", url {u}"))
                .unwrap_or_default();
            ctx.io.out_line(&format!(
                "Catalogue: tier {tier}{inc}{exc}{url} (see `provider models {name}`)"
            ));
        }
    }
    Ok(())
}

fn live_door_codex_state(paths: &LayoutPaths) -> (Option<u32>, Option<(String, String)>) {
    let door = read_front_door_state(&RealDoorFs, Path::new(&paths.frontdoor_state_file), true)
        .ok()
        .flatten();
    let recorded_pid = door.as_ref().and_then(|d| d.port.and(d.supervisor_pid));
    let sup_pid = recorded_pid.filter(|&p| real_is_process_running(p));
    let record = sup_pid.and_then(|p| {
        read_front_door_codex_record(&RealDoorFs, Path::new(&paths.frontdoor_dir), p, true)
            .ok()
            .flatten()
            .map(|r| (r.codex_home, r.generation))
    });
    (sup_pid, record)
}

fn codex_cli_version_for_refresh(env: &BTreeMap<String, String>) -> Option<String> {
    let out = RealRunPort.run_with_options(
        "codex",
        &["--version"],
        &CommandRunOptions {
            env: Some(env.clone()),
            timeout_ms: Some(5_000),
            ..CommandRunOptions::default()
        },
    );
    if out.status != Some(0) {
        return None;
    }
    out.stdout
        .split_once("codex-cli")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(str::to_owned)
}

fn format_fingerprint_rev(fp: agent_shim_door::state::FileFingerprint) -> String {
    format!("{}:{}", fp.mtime_ms, fp.size_bytes)
}

fn refresh_catalogue_for_cli(
    ctx: &CliContext<'_>,
    name: &str,
    found: &Value,
    env: &BTreeMap<String, String>,
    home: &str,
    sup_pid: Option<u32>,
    generation: Option<&str>,
) -> Result<agent_shim_core::launcher_core::catalogue::CatalogueCache, CliError> {
    let door_fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let dns_cfg = DnsConfig::system().unwrap_or_default();
    let lookup = Arc::new(DoorLookup::with_config(dns_cfg));
    let dialer = Arc::new(DoorDialer::new(
        Arc::new(SourcePortRange::default_door_range()),
        lookup,
    ));
    let http_client = Arc::new(PooledHttpClient::new(dialer));
    let upstream_fetch: Arc<dyn UpstreamFetch> =
        Arc::new(PooledUpstreamFetch::new(Arc::clone(&http_client)));
    let cat_fetch: Arc<dyn CatalogueFetch> =
        Arc::new(UpstreamCatalogueFetch(Arc::clone(&upstream_fetch)));
    let async_creds: Arc<dyn AsyncCredentialPort> = Arc::new(RealAsyncCredentialPort::new(false));
    let resolver = Arc::new(SharedCredentialResolver::new());
    let now_fn: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(now_epoch_ms);

    let login =
        (provider_kind(found) == "codex").then(|| resolve_codex_config(found.get("codex")).login);
    let codex_home = env
        .get("CODEX_HOME")
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| Path::new(home).join(".codex"), PathBuf::from);
    let auth_source = login.map(|lg| {
        if lg.as_str() == "chatgpt-sign-in" {
            PathBuf::from(&ctx.paths.chatgpt_sign_in_file)
        } else {
            codex_home.join("auth.json")
        }
    });
    let initial_rev = auth_source.as_ref().and_then(|src| {
        RealDoorFs
            .lstat_fingerprint(src)
            .ok()
            .flatten()
            .map(format_fingerprint_rev)
    });

    let codex_auth: Option<Arc<dyn CodexAuthStore>> = login.map(|lg| {
        let auth_fs: Arc<dyn CodexAuthFs> = Arc::new(DoorCodexAuthFs(Arc::clone(&door_fs)));
        if lg.as_str() == "chatgpt-sign-in" {
            let siwc = Arc::new(SiwcPorts::with_pooled_http(Arc::clone(&http_client)));
            Arc::new(SiwcStore::new(
                PathBuf::from(&ctx.paths.chatgpt_sign_in_file),
                auth_fs,
                siwc,
                format!("cli-refresh-{}", pid()),
            )) as Arc<dyn CodexAuthStore>
        } else {
            Arc::new(CodexCliAuthStore::new(
                codex_home.join("auth.json"),
                CodexCliAuthPorts {
                    fs: auth_fs,
                    fetch: Arc::clone(&upstream_fetch),
                    now_ms: Arc::clone(&now_fn),
                    temp_suffix: format!("cli-refresh-{}", pid()),
                },
            )) as Arc<dyn CodexAuthStore>
        }
    });
    let codex_version = login
        .filter(|lg| lg.as_str() == "codex-cli")
        .and_then(|_| codex_cli_version_for_refresh(env));

    let owner = match (sup_pid, generation) {
        (Some(p), Some(g)) => Some(CatalogueOwner {
            pid: p,
            generation: g.to_owned(),
        }),
        _ => None,
    };

    let write_binding = match (sup_pid, generation, auth_source.clone()) {
        (Some(p), Some(g), Some(src)) => {
            let cat_dir = ctx.paths.catalogue_dir.clone();
            let gen_owned = g.to_owned();
            let fs_clone = Arc::clone(&door_fs);
            Some(Arc::new(move |prov_name: &str, fp: &str| {
                let rev = fs_clone
                    .lstat_fingerprint(&src)
                    .map_err(|e| {
                        std::io::Error::new(
                            e.kind(),
                            format!("Codex login revision is unavailable: {e}"),
                        )
                    })?
                    .map(format_fingerprint_rev)
                    .or_else(|| initial_rev.clone())
                    .ok_or_else(|| std::io::Error::other("Codex login revision is unavailable"))?;
                let dest = catalogue_binding_path(&cat_dir, prov_name, Some((p, &gen_owned)));
                let body = json!({
                    "fingerprint": fp,
                    "source": src.to_string_lossy(),
                    "revision": rev,
                })
                .to_string();
                fs_clone.write_file_private(Path::new(&dest), &body)
            }) as agent_shim_door::keepers::WriteBindingFn)
        }
        _ => None,
    };

    let name_owned = name.to_owned();
    let deps = RefreshCatalogueDeps {
        paths: ctx.paths.clone(),
        fs: door_fs,
        owner,
        fetch: cat_fetch,
        cred_port: async_creds,
        resolver,
        env: env.clone(),
        codex_auth,
        codex_version,
        now_ms: now_fn,
        write_binding,
    };
    run_async_sync(move || async move { refresh_provider_catalogue(&name_owned, &deps).await })
        .map_err(|e| CliError::Failure(e.message))
}

fn models_to_json(models: &[CatalogueModel]) -> Value {
    Value::Array(models.iter().map(CatalogueModel::to_json).collect())
}

fn cmd_models(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let refresh = parsed.flag("refresh");
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    let found = read_provider(&RealConfigFs, &ctx.paths, name, &parse_url)?
        .ok_or_else(|| provider_not_found(name))?;

    let door_fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);
    let reader = TolerantReader::new(Arc::clone(&door_fs), OnUnreadable::RaiseAll);
    let stored = StoredCatalogue::new(ctx.paths.clone(), reader.clone());

    if provider_kind(&found) == "codex" {
        let (sup_pid, record) = live_door_codex_state(&ctx.paths);
        if sup_pid.is_some() && record.is_none() {
            return Err(CliError::Usage(
                "The serving front door's Codex home or catalogue generation is unavailable."
                    .to_owned(),
            ));
        }
        let home_str = resolve_home_dir(&ctx.env);
        let mut codex_env = ctx.env.clone();
        if let Some((ref door_home, _)) = record {
            codex_env.insert("CODEX_HOME".to_owned(), door_home.clone());
        }
        let cache = if refresh {
            let gen_str = record.as_ref().map(|(_, g)| g.as_str());
            let c = refresh_catalogue_for_cli(
                ctx, name, &found, &codex_env, &home_str, sup_pid, gen_str,
            )?;
            let (cur_pid, cur_rec) = live_door_codex_state(&ctx.paths);
            if sup_pid != cur_pid || record != cur_rec {
                return Err(CliError::Usage(
                    "The front door changed during catalogue refresh; refresh again.".to_owned(),
                ));
            }
            c
        } else {
            let owner = match (sup_pid, record.as_ref()) {
                (Some(p), Some((_, g))) => Some(CatalogueOwner {
                    pid: p,
                    generation: g.clone(),
                }),
                _ => None,
            };
            let raw = stored.cache_text(name, owner.as_ref()).map_err(|err| {
                CliError::Usage(format!(
                    "The stored catalogue of \"{name}\" cannot be read ({}); fix the permissions of the file or run `agent-shim provider models {name} --refresh`.",
                    err.fault
                ))
            })?;
            let c = parse_catalogue_cache(raw.as_deref()).ok_or_else(|| {
                CliError::Usage(format!(
                    "No catalogue has been fetched for \"{name}\" yet; run `agent-shim provider models {name} --refresh`."
                ))
            })?;
            if c.supervisor_pid != sup_pid {
                return Err(CliError::Usage(format!(
                    "The catalogue for \"{name}\" belongs to a different front door; refresh it before reading."
                )));
            }
            let fp = saved_catalogue_fingerprint(
                &found,
                &ctx.paths,
                &codex_env,
                &home_str,
                &reader,
            )
            .map_err(|fault| {
                CliError::Usage(format!(
                    "The login of the Codex provider \"{name}\" cannot be read ({fault}); fix the permissions of its file."
                ))
            })?;
            if fp.is_none() || c.credential_fingerprint.as_deref() != fp.as_deref() {
                return Err(CliError::Usage(format!(
                    "The catalogue for \"{name}\" belongs to a different Codex account; refresh it before reading."
                )));
            }
            c
        };

        let listed: Vec<String> = provider_model_rows(&found, Some(&cache.models))
            .into_iter()
            .map(|r| r.model)
            .collect();
        let fetched_at = iso_of(cache.fetched_at).unwrap_or_default();
        let shown_url = display_base_url(&cache.url);
        if json_out {
            print_json(
                &mut ctx.io,
                &json!({
                    "name": name,
                    "url": shown_url,
                    "fetchedAt": fetched_at,
                    "models": models_to_json(&cache.models),
                    "listed": listed,
                }),
            );
            return Ok(());
        }
        ctx.io.out_line(&format!(
            "Catalogue of {name}: {} models from {shown_url}, fetched {fetched_at}; /model lists {}.",
            cache.models.len(),
            listed.len()
        ));
        let listed_set: BTreeSet<&str> = listed.iter().map(String::as_str).collect();
        for model in &cache.models {
            let mark = if listed_set.contains(model.id.as_str()) {
                "*"
            } else {
                " "
            };
            let suffix = model
                .name
                .as_ref()
                .map_or_else(String::new, |n| format!("  ({n})"));
            ctx.io.out_line(&format!("{mark} {}{suffix}", model.id));
        }
        return Ok(());
    }

    if provider_kind(&found) != "http" || found.get("catalogue").is_none_or(Value::is_null) {
        return Err(CliError::Usage(format!(
            "Provider \"{name}\" has no catalogue setting. Set one with `agent-shim provider set {name} --catalogue-tier <tier>`."
        )));
    }

    let tier = found
        .get("catalogue")
        .and_then(|c| c.get("tier"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let include: Option<Vec<String>> = found
        .get("catalogue")
        .and_then(|c| c.get("include"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    let exclude: Option<Vec<String>> = found
        .get("catalogue")
        .and_then(|c| c.get("exclude"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        });

    let cache = if refresh {
        let home_str = resolve_home_dir(&ctx.env);
        refresh_catalogue_for_cli(ctx, name, &found, &ctx.env, &home_str, None, None)?
    } else {
        let raw = stored.cache_text(name, None).map_err(|err| {
            CliError::Usage(format!(
                "The stored catalogue of \"{name}\" cannot be read ({}); fix the permissions of the file or run `agent-shim provider models {name} --refresh`.",
                err.fault
            ))
        })?;
        let digest_raw = stored.digest_text(name).map_err(|err| {
            CliError::Usage(format!(
                "The stored catalogue of \"{name}\" cannot be read ({}); fix the permissions of the file or run `agent-shim provider models {name} --refresh`.",
                err.fault
            ))
        })?;
        let c = parse_catalogue_cache(raw.as_deref());
        let digest = parse_catalogue_settings(digest_raw.as_deref());
        if let Some(ref cache_val) = c
            && !catalogue_matches_settings(digest.as_ref(), cache_val.fetched_at, &found)
        {
            let msg = if digest.is_none() {
                format!(
                    "The catalogue stored for \"{name}\" has no record of the settings it was fetched under (it was stored by a release that did not keep one); the front door fetches it again shortly, or run `agent-shim provider models {name} --refresh`."
                )
            } else {
                format!(
                    "The catalogue stored for \"{name}\" was fetched under a base URL, catalogue URL or credential other than the provider's current ones; the front door fetches it again shortly, or run `agent-shim provider models {name} --refresh`."
                )
            };
            return Err(CliError::Usage(msg));
        }
        c.ok_or_else(|| {
            CliError::Usage(format!(
                "No catalogue has been fetched for \"{name}\" yet: the front door fetches it shortly after it starts, or run `agent-shim provider models {name} --refresh`."
            ))
        })?
    };

    let listed = filter_catalogue(&cache.models, include.as_deref(), exclude.as_deref());
    let fetched_at = iso_of(cache.fetched_at).unwrap_or_default();
    let shown_url = display_base_url(&cache.url);
    if json_out {
        let listed_ids: Vec<Value> = listed.iter().map(|m| Value::String(m.id.clone())).collect();
        print_json(
            &mut ctx.io,
            &json!({
                "name": name,
                "tier": tier,
                "url": shown_url,
                "fetchedAt": fetched_at,
                "models": models_to_json(&cache.models),
                "listed": listed_ids,
            }),
        );
        return Ok(());
    }

    ctx.io.out_line(&format!(
        "Catalogue of {name}: {} models from {shown_url}, fetched {fetched_at}; /model lists {} as tier {tier}.",
        cache.models.len(),
        listed.len()
    ));
    let listed_ids: BTreeSet<&str> = listed.iter().map(|m| m.id.as_str()).collect();
    for model in &cache.models {
        let mark = if listed_ids.contains(model.id.as_str()) {
            "*"
        } else {
            " "
        };
        let suffix = model
            .name
            .as_ref()
            .map_or_else(String::new, |n| format!("  ({n})"));
        ctx.io.out_line(&format!("{mark} {}{suffix}", model.id));
    }
    Ok(())
}

fn cmd_remove(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let yes = parsed.flag("yes");
    let json_out = parsed.flag("json");
    let name = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <name>.".to_owned()))?;
    if !provider_exists(&RealConfigFs, &ctx.paths, name)? {
        return Err(provider_not_found(name));
    }
    confirm_removal(ctx, yes, &format!("provider \"{name}\""))?;
    remove_provider(&RealConfigFs, &ctx.paths, name)?;
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "provider",
            name: name.to_owned(),
            value: None,
            removed: None,
        },
        |io| {
            io.out_line(&format!("Removed provider \"{name}\"."));
        },
    );
    Ok(())
}

fn is_uuid_dir_name(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts.iter().map(|p| p.len()).collect::<Vec<_>>() == [8, 4, 4, 4, 12]
        && parts
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Moves provider `from`'s slice of each usage snapshot to `to`, unless `to` already has a newer one. Every snapshot is read and validated before any is written.
fn migrate_provider_snapshots(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
) -> Result<Vec<String>, CliError> {
    let dir = Path::new(&paths.usage_snapshots_dir);
    let snapshots = list_usage_snapshots(&RealConfigFs, dir)
        .map_err(|err| CliError::Failure(err.to_string()))?;
    let mut updated = Vec::new();
    for snapshot in snapshots {
        let id = snapshot.identity;
        let dest = snapshot_path(dir, &id).map_err(CliError::Failure)?;
        let raw = std::fs::read_to_string(&dest).map_err(state_failure)?;
        let mut snap = serde_json::from_str::<Value>(&raw)
            .map_err(|err| CliError::Failure(err.to_string()))?;
        let Some(providers) = snap.get_mut("providers").and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(slice) = providers.shift_remove(from) else {
            continue;
        };
        if !providers.contains_key(to) {
            providers.insert(to.to_owned(), slice);
        }
        let pretty = agent_shim_core::config_store::json_pretty(&snap);
        replace_private_file(&dest, &format!("{pretty}\n")).map_err(state_failure)?;
        updated.push(format!("usage {id}"));
    }
    Ok(updated)
}

fn state_failure(err: std::io::Error) -> CliError {
    CliError::Failure(err.to_string())
}

/// Replaces a file with one only its owner can read, leaving its directory's mode as it is, as the TypeScript's private write does.
fn replace_private_file(path: &Path, text: &str) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temp).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        #[cfg(unix)]
        agent_shim_os::fs::chmod_0600(&temp)?;
        std::fs::rename(&temp, path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Renames `src` to `dst` when it is there, saying whether it was.
fn rename_if_exists(src: &Path, dst: &Path) -> Result<bool, CliError> {
    if !src.exists() {
        return Ok(false);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(state_failure)?;
    }
    std::fs::rename(src, dst).map_err(state_failure)?;
    Ok(true)
}

fn migrate_provider_catalogues(
    paths: &LayoutPaths,
    from: &str,
    to: &str,
) -> Result<Vec<String>, CliError> {
    let mut moved = Vec::new();
    let from_cache = PathBuf::from(catalogue_cache_path(&paths.catalogue_dir, from, None));
    let to_cache = PathBuf::from(catalogue_cache_path(&paths.catalogue_dir, to, None));
    if rename_if_exists(&from_cache, &to_cache)? {
        moved.push("catalogue".to_owned());
    }
    let from_digest = PathBuf::from(catalogue_settings_path(&paths.catalogue_dir, from));
    let to_digest = PathBuf::from(catalogue_settings_path(&paths.catalogue_dir, to));
    if rename_if_exists(&from_digest, &to_digest)? {
        moved.push("catalogue digest".to_owned());
    }
    let from_binding = PathBuf::from(catalogue_binding_path(&paths.catalogue_dir, from, None));
    let to_binding = PathBuf::from(catalogue_binding_path(&paths.catalogue_dir, to, None));
    if rename_if_exists(&from_binding, &to_binding)? && !moved.iter().any(|m| m == "catalogue") {
        moved.push("catalogue".to_owned());
    }

    let sups_dir = Path::new(&paths.catalogue_dir).join("supervisors");
    if let Ok(sups) = std::fs::read_dir(&sups_dir) {
        for sup_entry in sups.filter_map(Result::ok) {
            let pid_str = sup_entry.file_name().to_string_lossy().into_owned();
            let Ok(sup_pid) = pid_str.parse::<u32>() else {
                continue;
            };
            if sup_pid == 0 || sup_pid.to_string() != pid_str || !sup_entry.path().is_dir() {
                continue;
            }
            let Ok(gens) = std::fs::read_dir(sup_entry.path()) else {
                continue;
            };
            for gen_entry in gens.filter_map(Result::ok) {
                let gen_str = gen_entry.file_name().to_string_lossy().into_owned();
                if !gen_entry.path().is_dir() || !is_uuid_dir_name(&gen_str) {
                    continue;
                }
                for loc_fn in [catalogue_cache_path, catalogue_binding_path] {
                    let s = PathBuf::from(loc_fn(
                        &paths.catalogue_dir,
                        from,
                        Some((sup_pid, &gen_str)),
                    ));
                    let d =
                        PathBuf::from(loc_fn(&paths.catalogue_dir, to, Some((sup_pid, &gen_str))));
                    if rename_if_exists(&s, &d)? && !moved.iter().any(|m| m == "catalogue") {
                        moved.push("catalogue".to_owned());
                    }
                }
            }
        }
    }
    Ok(moved)
}

/// Moves the credential cached under provider `from` to `to` in each store that may hold one: the file store, and the Keychain when the provider caches there.
fn move_cached_credential(ctx: &CliContext<'_>, from: &str, to: &str) -> Result<bool, CliError> {
    let cache = read_provider(&RealConfigFs, &ctx.paths, to, &parse_url)
        .ok()
        .flatten()
        .as_ref()
        .and_then(existing_provider_cache);
    let keychain = cache.is_some_and(|cache| {
        effective_store(&cache, cfg!(target_os = "macos")) == CredentialCacheStore::Keychain
    });
    let stores: &[CredentialCacheStore] = if keychain {
        &[CredentialCacheStore::File, CredentialCacheStore::Keychain]
    } else {
        &[CredentialCacheStore::File]
    };
    let port = RealCredentialCachePort::new(ctx.paths.clone());
    let (old_key, new_key) = (provider_cache_key(from), provider_cache_key(to));
    let mut moved = false;
    for store in stores {
        if let Some(entry) = port.read(*store, &old_key).map_err(CliError::Failure)? {
            port.write(*store, &new_key, &entry)
                .map_err(CliError::Failure)?;
            port.remove(*store, &old_key).map_err(CliError::Failure)?;
            moved = true;
        }
    }
    Ok(moved)
}

fn cmd_rename(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let from = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <old>.".to_owned()))?;
    let to = parsed
        .args
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <new>.".to_owned()))?;

    let report = rename_provider(
        &RealConfigFs,
        &ctx.paths,
        from,
        to,
        &is_time_zone,
        &parse_url,
        pid(),
        &next_token(),
    )?;

    let mut updated = report.rewritten;
    updated.extend(migrate_provider_snapshots(&ctx.paths, from, to)?);
    updated.extend(migrate_provider_catalogues(&ctx.paths, from, to)?);
    if move_cached_credential(ctx, from, to)? {
        updated.push("credential cache".to_owned());
    }

    let payload = json!({
        "from": report.from,
        "to": report.to,
        "updated": updated,
    });

    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Renamed,
            kind: "provider",
            name: to.to_owned(),
            value: Some(payload),
            removed: None,
        },
        |io| {
            io.out_line(&format!("Renamed provider \"{from}\" to \"{to}\"."));
            for place in &updated {
                io.out_line(&format!("  updated {place}"));
            }
            io.out_line(&format!(
                "\"{from}\" still resolves to \"{to}\" for sessions launched under it. Once none is running, `agent-shim provider unalias {from}` forgets it."
            ));
        },
    );
    Ok(())
}

fn cmd_unalias(parsed: &Parsed, ctx: &mut CliContext<'_>) -> Result<(), CliError> {
    let json_out = parsed.flag("json");
    let alias = parsed
        .args
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::Usage("Missing required argument <alias>.".to_owned()))?;
    remove_provider_alias(&RealConfigFs, &ctx.paths, alias, pid(), &next_token())?;
    report_mutation(
        &mut ctx.io,
        json_out,
        &MutationReport {
            action: MutationAction::Removed,
            kind: "provider alias",
            name: alias.to_owned(),
            value: None,
            removed: None,
        },
        |io| {
            io.out_line(&format!("Forgot the former provider name \"{alias}\"."));
        },
    );
    Ok(())
}

/// Ensures `ConfigStoreError` stays imported if only matched via `?` in `CliError::from`.
#[allow(dead_code)]
fn _use_store_err(e: ConfigStoreError) -> CliError {
    CliError::from(e)
}
