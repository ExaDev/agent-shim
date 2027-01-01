//! The corpus functions of the front door and of what it translates for: Codex, Antigravity and headroom.

use std::collections::BTreeMap;

use agent_shim::headroom::commands::{
    HeadroomSessionStatus, HeadroomStatus, format_headroom_status, headroom_proxy_args,
    headroom_spawn_env,
};
use agent_shim::headroom::settings::{
    HeadroomGlobalConfig, hash_settings, settings_args, settings_env, settings_of,
};
use agent_shim::headroom::supervisor::{
    UndeterminedFrontDoor, backoff_for_attempt, resolve_supervisor_config, version_satisfies,
};
use agent_shim_core::antigravity_core::quota::{
    AntigravityQuotaBucket, AntigravityQuotaMap, AntigravityQuotaParams,
    antigravity_quota_exhaustion, parse_quota_exhaustion, parse_retry_after_default_seconds,
    quota_with_exhaustions, unified_antigravity_quota_headers,
};
use agent_shim_core::antigravity_core::recursive_schema::relax_rejected_recursive_property;
use agent_shim_core::antigravity_core::signatures::SignatureStore;
use agent_shim_core::antigravity_core::translate::{self as antigravity, AntigravityRouting};
use agent_shim_core::check_report::{CustomHeaderEntry, merge_anthropic_custom_headers};
use agent_shim_core::codex_core::anthropic::{
    AnthropicMessagesRequest, AnthropicSystem, parse_messages_request,
};
use agent_shim_core::codex_core::auth::{
    catalogue_credential_fingerprint, cli_catalogue_fingerprint, parse_catalogue_binding,
};
use agent_shim_core::codex_core::identity::{
    CodexCredentialGuardResult, canonical_codex_home, codex_credential_guard,
};
use agent_shim_core::codex_core::translate as codex;
use agent_shim_core::doctor::checks::{
    AllowlistDrift, DaemonIdentity, EarlierReleaseDaemon, daemon_identity,
    diagnose_allowlist_drift, earlier_release_allowlist_hash, format_allowlist_file,
    hash_allowlist, is_moving_git_source, parse_allowlist_file, parse_siwc_file, pinned_git_commit,
};
use agent_shim_door::codex::{
    AuthorizeRequest, ReturningHint, build_authorize_url, format_siwc_file, parse_callback,
};
use agent_shim_door::headroom_routing::{
    AllowlistFileProblem, RoutingScope, with_routing_choice_document,
};
use agent_shim_door::keepers::HeadroomStateRecord;
use serde_json::{Map, Value, json};

mod catalogue;
mod front_door;

/// The functions [`call`] answers for.
pub const FUNCTIONS: &[&str] = &[
    "antigravity.antigravityQuotaExhaustion",
    "antigravity.buildCloudHeaders",
    "antigravity.buildCloudUrl",
    "antigravity.mapEffort",
    "antigravity.mapModel",
    "antigravity.parseQuotaExhaustion",
    "antigravity.parseRetryAfterSeconds",
    "antigravity.quotaWithExhaustions",
    "antigravity.relaxRejectedRecursiveProperty",
    "antigravity.resolveAntigravityConfig",
    "antigravity.shortToolName",
    "antigravity.systemToInstruction",
    "antigravity.translateRequest",
    "antigravity.unifiedAntigravityQuotaHeaders",
    "catalogue.catalogueBindingPath",
    "catalogue.catalogueCachePath",
    "catalogue.catalogueGenerationDir",
    "catalogue.catalogueHeaders",
    "catalogue.catalogueMatchesSettings",
    "catalogue.catalogueSettingsFingerprint",
    "catalogue.catalogueSettingsPath",
    "catalogue.catalogueSettingsText",
    "catalogue.catalogueUrls",
    "catalogue.couldNotConnectMessage",
    "catalogue.displayBaseUrl",
    "catalogue.fetchCatalogue",
    "catalogue.filterCatalogue",
    "catalogue.isCatalogueStale",
    "catalogue.parseCatalogueBody",
    "catalogue.parseCatalogueCache",
    "catalogue.parseCatalogueSettings",
    "catalogue.probeProviderReachabilities",
    "catalogue.probeProviderReachability",
    "catalogue.pushFrontDoor",
    "catalogue.pushFrontDoorReadings",
    "catalogue.redactUrlIn",
    "catalogue.toolSurfaceOfPath",
    "codex.buildAuthorizeUrl",
    "codex.canonicalCodexHome",
    "codex.catalogueCredentialFingerprint",
    "codex.cliCatalogueFingerprint",
    "codex.codexCredentialGuard",
    "codex.mapEffort",
    "codex.mapModel",
    "codex.parseCallback",
    "codex.parseCatalogueBinding",
    "codex.parseSiwcFile",
    "codex.resolveCodexConfig",
    "codex.shortToolName",
    "codex.systemReminder",
    "codex.translateRequest",
    "door.alreadyHandingOverLine",
    "door.alreadyRetiringLine",
    "door.buildRcControlRequestPayload",
    "door.buildRcEndSessionPayload",
    "door.buildRcEventWriteBody",
    "door.buildRcFileSuggestionsPayload",
    "door.buildRcGetContextUsagePayload",
    "door.buildRcGetUsagePayload",
    "door.buildRcInterruptPayload",
    "door.buildRcKeepAlivePayload",
    "door.buildRcMarkReadBody",
    "door.buildRcMcpAuthenticatePayload",
    "door.buildRcMcpOAuthCallbackUrlPayload",
    "door.buildRcMcpReconnectPayload",
    "door.buildRcMcpStatusPayload",
    "door.buildRcReadFilePayload",
    "door.buildRcSetModelPayload",
    "door.buildRcSetPermissionModePayload",
    "door.buildRcUserMessagePayload",
    "door.canonicalRequestTarget",
    "door.capabilityFromProxyAuthorization",
    "door.connectProxyUrl",
    "door.declaredLength",
    "door.dialTargetOf",
    "door.encodedRequestMessage",
    "door.exitNowLine",
    "door.formatFrontDoorListeners",
    "door.formatFrontDoorStatus",
    "door.formatRcPendingList",
    "door.formatRcRateLimitInfo",
    "door.formatRcSessionEvent",
    "door.formatRcSessionList",
    "door.formatRcSessionStatus",
    "door.formatRcStreamEvent",
    "door.frontDoorLivenessFromPs",
    "door.handoverLine",
    "door.hasSeveralTopLevelModels",
    "door.identifyRequest",
    "door.internalHeaderValue",
    "door.ipBytes",
    "door.isEncoded",
    "door.isInterceptedHost",
    "door.isLiveCapability",
    "door.isMessagesInferencePath",
    "door.isMessagesRequest",
    "door.isPrivateAddress",
    "door.isRcContextUsageDetail",
    "door.isRcPermissionMode",
    "door.isRcReadFileEncoding",
    "door.isRcSessionExchange",
    "door.isRcSessionFamilyPath",
    "door.isSessionRecordName",
    "door.launchKeyOf",
    "door.lineageOf",
    "door.parseConnectTarget",
    "door.parseDialAuthority",
    "door.parseProviderPath",
    "door.parseRcChoiceFlags",
    "door.parseRcGoalOutput",
    "door.parseRcStreamEnvelope",
    "door.quotedForLog",
    "door.rcEventWriteResultFromAnswer",
    "door.rcExcerpt",
    "door.rcPersonTurnOf",
    "door.rcQuestionsOfToolRequest",
    "door.rcRateLimitInfoOf",
    "door.rcSelfHostOfflineAnswer",
    "door.rcSidebarSessionId",
    "door.rcWebFetchAllowsPrivateFromEnv",
    "door.redactBody",
    "door.redactHeaders",
    "door.redactText",
    "door.replacementLine",
    "door.requestClassOf",
    "door.resolveRcQuestionAnswers",
    "door.respawnDelayMs",
    "door.retireLine",
    "door.servedByPipeline",
    "door.sessionRecordName",
    "door.topLevelModel",
    "door.topLevelModels",
    "door.usageChangeEventOf",
    "door.withoutContentLength",
    "headroom.backoffForAttempt",
    "headroom.daemonIdentity",
    "headroom.diagnoseAllowlistDrift",
    "headroom.earlierReleaseAllowlistHash",
    "headroom.formatAllowlistFile",
    "headroom.formatHeadroomStatus",
    "headroom.hashAllowlist",
    "headroom.hashSettings",
    "headroom.headroomProxyArgs",
    "headroom.headroomSpawnEnv",
    "headroom.isMovingGitSource",
    "headroom.mergeAnthropicCustomHeaders",
    "headroom.parseAllowlistFile",
    "headroom.pinnedGitCommit",
    "headroom.resolveSupervisorConfig",
    "headroom.settingsArgs",
    "headroom.settingsEnv",
    "headroom.versionSatisfies",
    "headroom.withRoutingChoice",
];

/// A call's arguments, where one left out or `$undefined` is absent.
struct Args<'a>(&'a [Value]);

impl Args<'_> {
    fn value(&self, index: usize) -> Option<&Value> {
        self.0
            .get(index)
            .filter(|value| value.get("$undefined").is_none())
    }

    fn text(&self, index: usize) -> Option<&str> {
        self.value(index).and_then(Value::as_str)
    }

    fn number(&self, index: usize) -> Option<f64> {
        self.value(index).and_then(Value::as_f64)
    }

    fn flag(&self, index: usize) -> Option<bool> {
        self.value(index).and_then(Value::as_bool)
    }
}

fn undefined() -> Value {
    json!({ "$undefined": true })
}

/// `value`, or the corpus's `undefined`.
fn or_undefined<T: Into<Value>>(value: Option<T>) -> Value {
    value.map_or_else(undefined, Into::into)
}

fn raised(message: &str) -> Value {
    json!({ "$throws": { "name": "Error", "message": message } })
}

fn texts(value: Option<&Value>) -> Option<Vec<String>> {
    (value?.as_array()?.iter())
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn text_map(value: Option<&Value>) -> Option<BTreeMap<String, String>> {
    (value?.as_object()?.iter())
        .map(|(name, text)| Some((name.clone(), text.as_str()?.to_owned())))
        .collect()
}

fn member<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value
        .get(name)
        .filter(|member| member.get("$undefined").is_none())
}

fn text_member(value: &Value, name: &str) -> Option<String> {
    member(value, name)?.as_str().map(str::to_owned)
}

fn request(value: Option<&Value>) -> Option<AnthropicMessagesRequest> {
    parse_messages_request(value?).ok()
}

/// A tool name as shortened, which is all a case of it expects.
fn shortened(shorten: impl FnOnce(&mut BTreeMap<String, String>) -> String) -> Value {
    Value::String(shorten(&mut BTreeMap::new()))
}

pub fn call(name: &str, args: &[Value]) -> Option<Value> {
    let args = Args(args);
    match name.split_once('.')? {
        ("codex", function) => codex_call(function, &args),
        ("antigravity", function) => antigravity_call(function, &args),
        ("headroom", function) => headroom_call(function, &args),
        ("catalogue", function) => catalogue::call(function, &args),
        ("door", function) => front_door::call(function, &args),
        _ => None,
    }
}

fn codex_config_json(config: &codex::ResolvedCodexConfig) -> Value {
    let models = &config.models;
    json!({
        "defaultModel": config.default_model,
        "models": { "fable": models.fable, "opus": models.opus, "sonnet": models.sonnet, "haiku": models.haiku },
        "effort": config.effort.as_str(),
        "login": config.login.as_str(),
    })
}

fn codex_call(function: &str, args: &Args<'_>) -> Option<Value> {
    let config = |index| codex::resolve_codex_config(args.value(index));
    Some(match function {
        "resolveCodexConfig" => codex_config_json(&config(0)),
        "mapModel" => json!(codex::map_model(args.text(0)?, &config(1))),
        "mapEffort" => json!(codex::map_effort(&request(args.value(0))?, &config(1)).as_str()),
        "shortToolName" => {
            shortened(|names| codex::short_tool_name(args.text(0).unwrap_or(""), names))
        }
        "systemReminder" => json!(codex::system_reminder(args.text(0)?)),
        "translateRequest" => {
            let translated = codex::translate_request(&request(args.value(0))?, &config(1));
            json!({ "request": translated.request, "toolNames": translated.tool_names })
        }
        "buildAuthorizeUrl" => {
            let asked = args.value(0)?;
            json!(build_authorize_url(&AuthorizeRequest {
                client_id: text_member(asked, "clientId"),
                agent_name: text_member(asked, "agentName")?,
                redirect_uri: text_member(asked, "redirectUri")?,
                state: text_member(asked, "state")?,
                nonce: text_member(asked, "nonce")?,
                challenge: text_member(asked, "challenge")?,
                returning: member(asked, "returning").and_then(|hint| {
                    Some(ReturningHint {
                        id_token: text_member(hint, "idToken")?,
                        login_hint: text_member(hint, "loginHint"),
                    })
                }),
            }))
        }
        "parseCallback" => match parse_callback(args.text(0)?, args.text(1)?) {
            Ok(callback) => {
                let mut read = json!({ "code": callback.code, "scopes": callback.scopes });
                if let Some(id) = callback.client_id {
                    read["clientId"] = json!(id);
                }
                read
            }
            Err(error) => raised(error.message()),
        },
        "parseSiwcFile" => match parse_siwc_file(args.text(0)?, args.text(1)?) {
            Ok(file) => serde_json::from_str(&format_siwc_file(&file)).ok()?,
            Err(message) => raised(&message),
        },
        "catalogueCredentialFingerprint" => {
            json!(catalogue_credential_fingerprint(
                args.flag(0)?,
                args.text(1)?,
                args.text(2)
            ))
        }
        "cliCatalogueFingerprint" => match cli_catalogue_fingerprint(args.text(0)) {
            Ok(fingerprint) => or_undefined(fingerprint),
            Err(message) => raised(&message),
        },
        "parseCatalogueBinding" => or_undefined(parse_catalogue_binding(args.text(0)).map(|binding| {
            json!({ "fingerprint": binding.fingerprint, "source": binding.source, "revision": binding.revision })
        })),
        "canonicalCodexHome" => json!(canonical_codex_home(
            &text_map(args.value(0))?,
            args.text(1)?
        )),
        "codexCredentialGuard" => {
            match codex_credential_guard(&text_map(args.value(0))?, args.flag(1)?) {
                Ok(CodexCredentialGuardResult::Ok) => json!({ "ok": true }),
                Ok(CodexCredentialGuardResult::Refused { variable, message }) => {
                    json!({ "ok": false, "variable": variable, "message": message })
                }
                Err(message) => raised(&message),
            }
        }
        _ => return None,
    })
}

fn quota_of(value: Option<&Value>) -> Option<AntigravityQuotaMap> {
    let buckets = value?.as_object()?.iter();
    Some(
        buckets
            .map(|(key, bucket)| {
                let field = |name| member(bucket, name).and_then(Value::as_f64);
                let bucket = AntigravityQuotaBucket {
                    remaining_fraction: field("remaining_fraction"),
                    reset_in_seconds: field("reset_in_seconds"),
                };
                (key.clone(), bucket)
            })
            .collect(),
    )
}

fn quota_json(quota: &AntigravityQuotaMap) -> Value {
    let buckets = quota.iter().map(|(key, bucket)| {
        let mut fields = Map::new();
        for (name, value) in [
            ("remaining_fraction", bucket.remaining_fraction),
            ("reset_in_seconds", bucket.reset_in_seconds),
        ] {
            if let Some(value) = value {
                fields.insert(name.to_owned(), json!(value));
            }
        }
        (key.clone(), Value::Object(fields))
    });
    Value::Object(buckets.collect())
}

fn antigravity_config_json(config: &antigravity::ResolvedAntigravityConfig) -> Value {
    let models = &config.models;
    let given = |fields: Vec<(&str, Option<Value>)>| {
        let given = fields
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?)));
        Value::Object(given.collect())
    };
    let text = |value: &Option<String>| value.as_ref().map(|text| json!(text));
    json!({
        "mode": config.mode.as_str(),
        "defaultModel": config.default_model,
        "models": { "fable": models.fable, "opus": models.opus, "sonnet": models.sonnet, "haiku": models.haiku },
        "aliases": config.aliases,
        "degradeDownTiers": config.degrade_down_tiers,
        "effort": format!("{:?}", config.effort).to_lowercase(),
        "cloud": given(vec![
            ("endpoint", text(&config.cloud.endpoint)),
            ("projectId", text(&config.cloud.project_id)),
            ("location", text(&config.cloud.location)),
        ]),
        "local": given(vec![
            ("command", config.local.command.as_ref().map(|command| json!(command))),
            ("socketPath", text(&config.local.socket_path)),
        ]),
    })
}

/// The settings a case gives resolved, where a configuration writes each alias beside the tiers.
fn antigravity_config(resolved: Option<&Value>) -> antigravity::ResolvedAntigravityConfig {
    let mut written = resolved.cloned().unwrap_or_default();
    if let Some(aliases) = written.get("aliases").and_then(Value::as_object).cloned()
        && let Some(models) = written.get_mut("models").and_then(Value::as_object_mut)
    {
        models.extend(aliases);
    }
    antigravity::resolve_antigravity_config(Some(&written))
}

fn antigravity_call(function: &str, args: &Args<'_>) -> Option<Value> {
    let config = |index| antigravity_config(args.value(index));
    Some(match function {
        "resolveAntigravityConfig" => {
            antigravity_config_json(&antigravity::resolve_antigravity_config(args.value(0)))
        }
        "mapModel" => json!(antigravity::map_model(args.text(0)?, &config(1))),
        "mapEffort" => or_undefined(antigravity::map_effort(
            &request(args.value(0))?,
            &config(1),
        )),
        "shortToolName" => {
            shortened(|names| antigravity::short_tool_name(args.text(0).unwrap_or(""), names))
        }
        "systemToInstruction" => {
            let system = json!({ "messages": [], "system": args.value(0)? });
            let system: Option<AnthropicSystem> = request(Some(&system))?.system;
            or_undefined(antigravity::system_to_instruction(system.as_ref()))
        }
        "translateRequest" => {
            let quota = quota_of(args.value(2).and_then(|routing| member(routing, "quota")));
            let routing = args.value(2).and_then(|routing| {
                Some(AntigravityRouting {
                    quota: quota.as_ref(),
                    now_ms: member(routing, "nowMs")?.as_f64()?,
                    previous: member(routing, "previous").and_then(Value::as_str),
                })
            });
            let mut signatures = SignatureStore::new();
            for (id, signature) in text_map(args.value(3)).unwrap_or_default() {
                signatures.remember(id, signature);
            }
            let translated = antigravity::translate_request(
                &request(args.value(0))?,
                &config(1),
                routing.as_ref(),
                Some(&signatures),
            );
            json!({ "model": translated.model, "request": translated.request, "toolNames": translated.tool_names })
        }
        "buildCloudUrl" => json!(antigravity::build_cloud_url(&config(0), args.text(1)?)),
        "buildCloudHeaders" => json!(antigravity::build_cloud_headers(
            args.text(0)?,
            args.text(1) == Some("apiKey"),
            args.text(2),
        )),
        "relaxRejectedRecursiveProperty" => or_undefined(relax_rejected_recursive_property(
            args.value(0)?,
            args.text(1)?,
        )),
        "parseQuotaExhaustion" => or_undefined(
            parse_quota_exhaustion(args.text(0)?, args.number(1)?)
                .map(|spent| json!({ "model": spent.model, "resetAtMs": spent.reset_at_ms })),
        ),
        "parseRetryAfterSeconds" => {
            json!(parse_retry_after_default_seconds(
                args.text(0),
                args.number(1).unwrap_or(0.0)
            ))
        }
        "quotaWithExhaustions" => {
            let learnt = args.value(1)?.as_object()?.iter();
            let learnt = learnt
                .map(|(model, reset)| Some((model.clone(), reset.as_f64()?)))
                .collect::<Option<_>>()?;
            let quota = quota_of(args.value(0));
            let merged = quota_with_exhaustions(quota.as_ref(), &learnt, args.number(2)?);
            or_undefined(merged.as_ref().map(quota_json))
        }
        "antigravityQuotaExhaustion" => {
            let quota = quota_of(args.value(0));
            let spent = antigravity_quota_exhaustion(quota.as_ref(), args.text(1), args.number(2)?);
            or_undefined(spent.map(|spent| {
                let windows = spent
                    .exhausted_windows
                    .iter()
                    .map(|window| window.claim_name());
                json!({
                    "window": spent.window.claim_name(),
                    "resetSec": spent.reset_sec,
                    "exhaustedWindows": windows.collect::<Vec<_>>(),
                })
            }))
        }
        "unifiedAntigravityQuotaHeaders" => {
            let params = args.value(0)?;
            let quota = quota_of(member(params, "quota"));
            json!(unified_antigravity_quota_headers(&AntigravityQuotaParams {
                quota: quota.as_ref(),
                rejected: member(params, "rejected").is_some_and(|rejected| rejected == true),
                now_ms: member(params, "nowMs")?.as_f64()?,
                model: member(params, "model").and_then(Value::as_str),
            }))
        }
        _ => return None,
    })
}

/// The status of a daemon that runs on headroom's own defaults, the only settings a case gives.
fn headroom_status(status: &Value) -> Option<HeadroomStatus> {
    let pid = |value: &Value, name| u32::try_from(member(value, name)?.as_u64()?).ok();
    let list = |name| member(status, name)?.as_array();
    let flag = |value: &Value, name| member(value, name)?.as_bool();
    if member(status, "settings")?
        .as_object()?
        .iter()
        .next()
        .is_some()
    {
        return None;
    }
    Some(HeadroomStatus {
        state: HeadroomStateRecord::from_json(member(status, "state")?)?,
        supervisor_alive: flag(status, "supervisorAlive")?,
        headroom_alive: flag(status, "headroomAlive")?,
        sessions: (list("sessions")?.iter())
            .map(|session| {
                Some(HeadroomSessionStatus {
                    pid: pid(session, "pid")?,
                    started_at: member(session, "startedAt")?.as_f64()?,
                    supervisor_pid: pid(session, "supervisorPid")?,
                    alive: flag(session, "alive")?,
                })
            })
            .collect::<Option<_>>()?,
        allowlist: texts(member(status, "allowlist"))?,
        allowlist_file: text_member(status, "allowlistFile")?,
        allowlist_file_problem: match member(status, "allowlistFileProblem") {
            None => None,
            Some(problem) => Some(AllowlistFileProblem {
                message: text_member(problem, "message")?,
                repairable: flag(problem, "repairable")?,
            }),
        },
        undetermined_front_doors: (list("undeterminedFrontDoors")?.iter())
            .map(|door| {
                Some(UndeterminedFrontDoor {
                    pid: pid(door, "pid")?,
                    origin: text_member(door, "origin")?,
                    reason: text_member(door, "reason")?,
                })
            })
            .collect::<Option<_>>()?,
        allowlist_drift: match member(status, "allowlistDrift") {
            None => None,
            Some(drift) if member(drift, "startedByEarlierRelease").is_some() => {
                Some(AllowlistDrift::EarlierRelease)
            }
            Some(drift) => Some(AllowlistDrift::File {
                missing_from_file: texts(member(drift, "missingFromFile"))?,
                stale_in_file: texts(member(drift, "staleInFile"))?,
                hash_lags: flag(drift, "hashLags")?,
            }),
        },
        settings: settings_of(&HeadroomGlobalConfig::default()),
        settings_drifted: flag(status, "settingsDrifted")?,
        log_path: text_member(status, "logPath")?,
        log_exists: flag(status, "logExists")?,
    })
}

fn headroom_call(function: &str, args: &Args<'_>) -> Option<Value> {
    let configured = |index| {
        args.value(index)
            .map(HeadroomGlobalConfig::from_json)
            .unwrap_or_default()
    };
    let settings = |index| settings_of(&configured(index));
    Some(match function {
        "settingsArgs" => json!(settings_args(&settings(0))),
        "settingsEnv" => json!(settings_env(&settings(0))),
        "hashSettings" => json!(hash_settings(&settings(0))),
        "headroomProxyArgs" => {
            json!(headroom_proxy_args(
                args.text(0)?,
                args.text(1)?,
                &settings(2)
            ))
        }
        "headroomSpawnEnv" => {
            json!(headroom_spawn_env(
                &text_map(args.value(0))?,
                &settings(1),
                args.text(2)
            ))
        }
        "resolveSupervisorConfig" => {
            let resolved = resolve_supervisor_config(&configured(0));
            json!({
                "source": resolved.source,
                "idleShutdownMinutes": resolved.idle_shutdown_minutes,
                "settings": resolved.settings.to_json(),
            })
        }
        "backoffForAttempt" => json!(backoff_for_attempt(
            u32::try_from(args.value(0)?.as_u64()?).ok()?
        )),
        "versionSatisfies" => json!(version_satisfies(args.text(0), args.text(1)?)),
        "isMovingGitSource" => json!(is_moving_git_source(args.text(0)?)),
        "pinnedGitCommit" => or_undefined(pinned_git_commit(args.text(0)?)),
        "formatAllowlistFile" => json!(format_allowlist_file(&texts(args.value(0))?)),
        "hashAllowlist" => json!(hash_allowlist(&texts(args.value(0))?)),
        "parseAllowlistFile" => json!(parse_allowlist_file(args.text(0)?)),
        "earlierReleaseAllowlistHash" => {
            json!(earlier_release_allowlist_hash(
                args.value(0)?.as_array()?,
                args.text(1)
            ))
        }
        "mergeAnthropicCustomHeaders" => {
            let existing: Vec<Option<&str>> = args
                .value(0)?
                .as_array()?
                .iter()
                .map(Value::as_str)
                .collect();
            let additions = args.value(1)?.as_array()?.iter();
            let additions: Option<Vec<_>> = additions
                .map(|entry| {
                    Some(CustomHeaderEntry {
                        name: text_member(entry, "name")?,
                        value: text_member(entry, "value")?,
                    })
                })
                .collect();
            json!(merge_anthropic_custom_headers(&existing, &additions?))
        }
        "diagnoseAllowlistDrift" => {
            let facts = args.value(0)?;
            let earlier = member(facts, "earlierRelease").and_then(|daemon| {
                let admits_serving_door = member(daemon, "admitsServingDoor")?.as_bool()?;
                Some(EarlierReleaseDaemon {
                    admits_serving_door,
                })
            });
            let drift = diagnose_allowlist_drift(
                &texts(member(facts, "allowlist"))?,
                text_member(facts, "fileContent").as_deref(),
                text_member(facts, "recordedHash").as_deref(),
                earlier,
            );
            or_undefined(drift.map(|drift| match drift {
                AllowlistDrift::EarlierRelease => json!({ "startedByEarlierRelease": true }),
                AllowlistDrift::File { missing_from_file, stale_in_file, hash_lags } => {
                    json!({ "missingFromFile": missing_from_file, "staleInFile": stale_in_file, "hashLags": hash_lags })
                }
            }))
        }
        "daemonIdentity" => json!(match daemon_identity(args.text(0), args.text(1)?) {
            DaemonIdentity::ThisRelease => "this-release",
            DaemonIdentity::EarlierRelease => "earlier-release",
            DaemonIdentity::NotHeadroom => "not-headroom",
            DaemonIdentity::Unreadable => "unreadable",
        }),
        "formatHeadroomStatus" => json!(format_headroom_status(&headroom_status(args.value(0)?)?)),
        "withRoutingChoice" => {
            let scope = args.value(1)?;
            let scope = match text_member(scope, "kind")?.as_str() {
                "global" => RoutingScope::Global,
                _ => RoutingScope::Session(text_member(scope, "sessionId")?),
            };
            let choice = args.value(2)?;
            with_routing_choice_document(
                args.value(0)?,
                &scope,
                member(choice, "viaHeadroom")?.as_bool()?,
                member(choice, "immediately")?.as_bool()?,
                member(choice, "nowMs")?.as_f64()?,
            )
        }
        _ => return None,
    })
}
