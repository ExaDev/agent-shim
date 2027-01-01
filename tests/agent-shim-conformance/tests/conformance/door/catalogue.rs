//! The corpus functions of a provider's model list, its reachability and the door's place in `doctor`, named `catalogue.*`.

use agent_shim_core::base_url::{display_base_url, redact_url_in};
use agent_shim_core::check_report::{
    ListenerVerdict, ProviderReachability, could_not_connect_message,
    probe_provider_reachabilities, probe_provider_reachability, provider_connect_timeout_ms,
};
use agent_shim_core::credentials::CredentialTarget;
use agent_shim_core::credentials::lending::tool_surface_of_path;
use agent_shim_core::doctor::checks::{
    FrontDoorListenerKind, FrontDoorListenerReading, FrontDoorSessionSummary,
    FrontDoorSupervisorListing, RcSelfHostMintFacts, push_front_door, push_front_door_readings,
};
use agent_shim_core::doctor::report::{DoctorSection, DoctorSeverity};
use agent_shim_core::launcher_core::catalogue::{
    CandidateFetchAttempt, CatalogueCache, CatalogueModel, catalogue_binding_path,
    catalogue_cache_path, catalogue_generation_dir, catalogue_headers, catalogue_matches_settings,
    catalogue_settings_fingerprint, catalogue_settings_path, catalogue_settings_text,
    catalogue_urls, evaluate_catalogue_responses, filter_catalogue, is_catalogue_stale,
    parse_catalogue_body, parse_catalogue_cache, parse_catalogue_settings,
};
use agent_shim_host::parse_url;
use serde_json::{Map, Value, json};

use super::{Args, member, or_undefined, text_member, texts};

fn whole<T: TryFrom<u64>>(value: Option<&Value>) -> Option<T> {
    T::try_from(value?.as_u64()?).ok()
}

/// The supervisor a path is asked for, when one is named.
fn supervisor<'a>(args: &'a Args<'_>) -> Option<(u32, &'a str)> {
    Some((whole(args.value(2))?, args.text(3)?))
}

fn models(value: Option<&Value>) -> Option<Vec<CatalogueModel>> {
    (value?.as_array()?.iter())
        .map(|model| {
            Some(CatalogueModel {
                id: text_member(model, "id")?,
                name: text_member(model, "name"),
            })
        })
        .collect()
}

fn models_json(models: &[CatalogueModel]) -> Value {
    models.iter().map(CatalogueModel::to_json).collect()
}

fn cache(value: Option<&Value>) -> Option<CatalogueCache> {
    parse_catalogue_cache(Some(&value?.to_string()))
}

fn target(credential: &Value) -> Option<CredentialTarget> {
    Some(match text_member(credential, "target")?.as_str() {
        "apiKey" => CredentialTarget::ApiKey,
        "oauthToken" => CredentialTarget::OauthToken,
        _ => CredentialTarget::Bearer,
    })
}

fn headers_json(credential: &Value) -> Option<Value> {
    let headers = catalogue_headers(target(credential)?, &text_member(credential, "token")?);
    let headers = headers
        .into_iter()
        .map(|(name, value)| (name, json!(value)));
    Some(Value::Object(headers.collect()))
}

/// A whole fetch: the URLs are asked in turn under the credential's headers, and the recorded answers judged.
fn fetched(asked: &Value, attempts: &Value, now: f64) -> Option<Value> {
    let configured = member(asked, "catalogue").and_then(|own| text_member(own, "url"));
    let base = text_member(member(asked, "provider")?, "baseUrl")?;
    let urls = catalogue_urls(&base, configured.as_deref(), &parse_url);
    let headers = headers_json(member(asked, "credential")?)?;
    let mut answers = Vec::new();
    for (index, attempt) in attempts.as_array()?.iter().enumerate() {
        let url = urls.get(index)?;
        if attempt["url"] != json!(url) || attempt["headers"] != headers {
            return Some(json!({ "askedOtherwise": url, "headers": headers }));
        }
        let answer = member(attempt, "answer").map_or_else(
            || CandidateFetchAttempt::Error(text_member(attempt, "fails").unwrap_or_default()),
            |answer| CandidateFetchAttempt::Response {
                status: whole(member(answer, "status")).unwrap_or_default(),
                body: answer["body"].clone(),
                located: member(answer, "located").and_then(Value::as_bool),
            },
        );
        answers.push((url.as_str(), answer));
    }
    Some(
        match evaluate_catalogue_responses(&answers, now, &parse_url) {
            Ok(cache) => cache.to_json(),
            Err(error) => json!({
                "message": error.message,
                "redirected": error.redirected,
                "unauthorised": error.unauthorised,
            }),
        },
    )
}

fn verdict(answer: &Value) -> Option<ListenerVerdict> {
    Some(if member(answer, "ok")?.as_bool()? {
        ListenerVerdict::Ok
    } else {
        ListenerVerdict::Err(text_member(answer, "reason")?)
    })
}

/// The lines for several providers, or what the probe was asked for when that is not what the recorded one was.
fn reachabilities(providers: &Value, port: &Value) -> Option<Value> {
    let http: Vec<(String, String, u64)> = (providers.as_array()?.iter())
        .filter_map(|entry| {
            let provider = member(entry, "provider")?;
            let dialled = text_member(provider, "kind").is_none_or(|kind| kind == "http");
            dialled.then_some(())?;
            Some((
                text_member(entry, "name")?,
                text_member(provider, "baseUrl")?,
                provider_connect_timeout_ms(provider),
            ))
        })
        .collect();
    let targets: Vec<(&str, &str, u64)> = (http.iter())
        .map(|(name, url, bound)| (name.as_str(), url.as_str(), *bound))
        .collect();
    let recorded = &port["calls"][0];
    let asked = std::cell::RefCell::new(Value::Null);
    let probe = |batch: &[(&str, u64)]| {
        *asked.borrow_mut() = (batch.iter())
            .map(|(url, bound)| json!({ "baseUrl": url, "timeoutMs": bound }))
            .collect();
        let answers = recorded["answer"].as_array();
        (answers.into_iter().flatten())
            .filter_map(verdict)
            .collect()
    };
    let Ok(lines) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        probe_provider_reachabilities(&targets, &probe, &parse_url)
    })) else {
        // The refusal is a panic, whose text the corpus does not hold.
        return Some(
            json!({ "$throws": { "name": "Error", "message": "the batch probe answered fewer verdicts than it was given base URLs" } }),
        );
    };
    if *asked.borrow() != recorded["args"][0] {
        return Some(json!({ "askedOtherwise": asked.into_inner() }));
    }
    Some(json!(lines))
}

fn reachability(args: &Args<'_>) -> Option<Value> {
    let provider = args.value(1)?;
    let recorded = &args.value(2)?["calls"][0];
    let bound = provider_connect_timeout_ms(provider);
    let base = text_member(provider, "baseUrl")?;
    if recorded["args"] != json!([base, bound]) {
        return Some(json!({ "askedOtherwise": [base, bound] }));
    }
    let answer = verdict(&recorded["answer"])?;
    Some(
        match probe_provider_reachability(
            args.text(0)?,
            &base,
            bound,
            &|_, _| answer.clone(),
            &parse_url,
        ) {
            ProviderReachability::Ok => json!({ "ok": true }),
            ProviderReachability::Failed(message) => json!({ "ok": false, "message": message }),
        },
    )
}

/// The findings a check pushes, each as the arguments it was pushed with.
fn findings(
    check: impl FnOnce(&mut dyn FnMut(DoctorSection, DoctorSeverity, String, Option<&str>)),
) -> Value {
    let mut pushed = Vec::new();
    check(&mut |section, severity, message, subject| {
        let mut finding = vec![
            json!(section.as_str()),
            json!(severity.as_str()),
            json!(message),
        ];
        finding.extend(subject.map(Value::from));
        pushed.push(Value::Array(finding));
    });
    Value::Array(pushed)
}

fn pids(value: Option<&Value>) -> Vec<u32> {
    let pids = value.and_then(Value::as_array).into_iter().flatten();
    pids.filter_map(|pid| whole(Some(pid))).collect()
}

fn supervisors(args: &Args<'_>) -> Option<Value> {
    let listing = args.value(0)?;
    let listing = if member(listing, "ok")?.as_bool()? {
        FrontDoorSupervisorListing::Ok {
            pids: pids(member(listing, "pids")),
        }
    } else {
        FrontDoorSupervisorListing::Err(text_member(listing, "message")?)
    };
    let sessions: Vec<FrontDoorSessionSummary> = (args.value(2)?.as_array()?.iter())
        .filter_map(|session| {
            Some(FrontDoorSessionSummary {
                pid: whole(member(session, "pid"))?,
                started_at: whole(member(session, "startedAt"))?,
                supervisor_pid: whole(member(session, "supervisorPid")),
            })
        })
        .collect();
    Some(findings(|mut push| {
        push_front_door(
            &mut push,
            &listing,
            whole(args.value(1)),
            &sessions,
            &pids(args.value(3)),
        );
    }))
}

fn readings(read: &Value) -> Value {
    let listeners: Option<Vec<FrontDoorListenerReading>> = member(read, "listeners")
        .and_then(Value::as_array)
        .and_then(|listeners| {
            (listeners.iter())
                .map(|reading| {
                    Some(FrontDoorListenerReading {
                        listener: if reading["listener"] == "provider" {
                            FrontDoorListenerKind::Provider
                        } else {
                            FrontDoorListenerKind::Connect
                        },
                        port: whole(member(reading, "port"))?,
                        ok: member(reading, "ok")?.as_bool()?,
                        reason: text_member(reading, "reason"),
                        elapsed_ms: member(reading, "elapsedMs")?.as_f64()?,
                    })
                })
                .collect()
        });
    let mint = member(read, "rcSelfHostMint").and_then(|mint| {
        Some(RcSelfHostMintFacts {
            attributable: member(mint, "attributable")?.as_bool()?,
            holders: whole(member(mint, "holders")),
        })
    });
    findings(|mut push| push_front_door_readings(&mut push, listeners.as_deref(), mint))
}

pub fn call(function: &str, args: &Args<'_>) -> Option<Value> {
    Some(match function {
        "catalogueCachePath" => {
            json!(catalogue_cache_path(
                args.text(0)?,
                args.text(1)?,
                supervisor(args)
            ))
        }
        "catalogueBindingPath" => {
            json!(catalogue_binding_path(
                args.text(0)?,
                args.text(1)?,
                supervisor(args)
            ))
        }
        "catalogueGenerationDir" => json!(catalogue_generation_dir(
            args.text(0)?,
            whole(args.value(1))?,
            args.text(2)?
        )),
        "catalogueSettingsPath" => json!(catalogue_settings_path(args.text(0)?, args.text(1)?)),
        "catalogueSettingsText" => {
            json!(catalogue_settings_text(args.text(0)?, args.number(1)?))
        }
        "parseCatalogueSettings" => {
            or_undefined(parse_catalogue_settings(args.text(0)).map(
                |digest| json!({ "settings": digest.settings, "fetchedAt": digest.fetched_at }),
            ))
        }
        "parseCatalogueCache" => {
            or_undefined(parse_catalogue_cache(args.text(0)).map(|cache| cache.to_json()))
        }
        "isCatalogueStale" => json!(is_catalogue_stale(&cache(args.value(0))?, args.number(1)?)),
        "catalogueUrls" => {
            let configured = args.value(1).and_then(|own| text_member(own, "url"));
            let base = text_member(args.value(0)?, "baseUrl")?;
            json!(catalogue_urls(&base, configured.as_deref(), &parse_url))
        }
        "parseCatalogueBody" => {
            models_json(&parse_catalogue_body(args.value(0).unwrap_or(&Value::Null)))
        }
        "filterCatalogue" => {
            let own = args.value(1)?;
            models_json(&filter_catalogue(
                &models(args.value(0))?,
                texts(member(own, "include")).as_deref(),
                texts(member(own, "exclude")).as_deref(),
            ))
        }
        "catalogueHeaders" => headers_json(args.value(0)?)?,
        "catalogueSettingsFingerprint" => json!(catalogue_settings_fingerprint(args.value(0)?)),
        "catalogueMatchesSettings" => {
            let text = args.value(0).map(Value::to_string);
            let digest = parse_catalogue_settings(text.as_deref());
            let fetched_at = member(args.value(1)?, "fetchedAt")?.as_f64()?;
            json!(catalogue_matches_settings(
                digest.as_ref(),
                fetched_at,
                args.value(2)?
            ))
        }
        "fetchCatalogue" => fetched(args.value(0)?, args.value(1)?, args.number(2)?)?,
        "couldNotConnectMessage" => json!(could_not_connect_message(
            args.text(0)?,
            args.text(1)?,
            args.text(2)?,
            &parse_url
        )),
        "probeProviderReachability" => reachability(args)?,
        "probeProviderReachabilities" => reachabilities(args.value(0)?, args.value(1)?)?,
        "pushFrontDoor" => supervisors(args)?,
        "pushFrontDoorReadings" => readings(args.value(0).unwrap_or(&Value::Object(Map::new()))),
        "displayBaseUrl" => json!(display_base_url(args.text(0)?, &parse_url)),
        "redactUrlIn" => json!(redact_url_in(args.text(0)?, args.text(1)?, &parse_url)),
        "toolSurfaceOfPath" => or_undefined(args.text(0).and_then(tool_surface_of_path)),
        _ => return None,
    })
}
