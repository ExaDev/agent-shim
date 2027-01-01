//! The corpus functions of the front door itself, named `door.*`.

use agent_shim::cli::error::CliError;
use agent_shim::cli::rc as cli;
use agent_shim_core::doctor::checks::FrontDoorListenerKind;
use agent_shim_core::launcher_core::catalogue::quoted_for_log;
use agent_shim_core::launcher_core::flags::{
    capability_from_proxy_authorization, connect_proxy_url,
};
use agent_shim_core::usage::windows::UsageSnapshot;
use agent_shim_door::capability::is_live_capability;
use agent_shim_door::capture::{redact_body, redact_headers, redact_text};
use agent_shim_door::control_api::{
    FrontDoorListenerReading, FrontDoorSessionStatus, FrontDoorStatus, RcReadFileOptions,
    RcWriteResult, format_front_door_listeners, format_front_door_status,
};
use agent_shim_door::events::{RcStreamEvent, usage_change_event_of};
use agent_shim_door::headroom_routing::HeadroomSocketTarget;
use agent_shim_door::lineage::lineage_of;
use agent_shim_door::rc_questions::{
    RcPendingQuestion, RcQuestionOption, RcQuestionParse, RcQuestionSelection,
    rc_questions_of_tool_request, resolve_rc_question_answers,
};
use agent_shim_door::rc_self_host::{is_rc_session_family_path, rc_self_host_offline_answer};
use agent_shim_door::rc_session_commands::{parse_rc_goal_output, rc_person_turn_of};
use agent_shim_door::rc_sessions::{
    RC_PENDING_SUMMARY_EXCERPT_CHARS, is_rc_session_exchange, rc_excerpt, rc_rate_limit_info_of,
};
use agent_shim_door::rc_stream::{SseParsedEvent, parse_rc_stream_envelope};
use agent_shim_door::rc_web_fetch::{is_private_address, rc_web_fetch_allows_private_from_env};
use agent_shim_door::rc_writes as writes;
use agent_shim_door::replacement::{
    DoorExitFacts, ReplacementFacts, ReplacementReason, ReplacementSignal,
    already_handing_over_line, already_retiring_line, exit_now_line, handover_line,
    replacement_line, retire_line,
};
use agent_shim_door::route::{
    declared_length, encoded_request_message, identify_request, internal_header_value, is_encoded,
    is_messages_inference_path, is_messages_request, parse_provider_path, request_class_of,
    without_content_length,
};
use agent_shim_door::state::{
    FrontDoorLaunch, FrontDoorState, is_session_record_name, launch_key_of, session_record_name,
};
use agent_shim_door::supervisor::{PsRun, front_door_liveness_from_ps};
use agent_shim_door::top_level_json::{
    TopLevelModel, has_several_top_level_models, top_level_model, top_level_models,
};
use agent_shim_door::watchdog::respawn_delay_ms;
use agent_shim_host::{canonical_request_target, dial_target_of};
use agent_shim_net::authority::{DialAuthority, parse_connect_target, parse_dial_authority};
use agent_shim_net::connect::{is_intercepted_host, served_by_pipeline};
use agent_shim_net::x509::ip_bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use serde_json::{Value, json};

use super::{Args, member, or_undefined, raised, text_map, text_member, texts, undefined};

fn whole<T: TryFrom<u64>>(value: Option<&Value>) -> Option<T> {
    T::try_from(value?.as_u64()?).ok()
}

/// The object of the members given, where one that is absent is left out.
fn given<const N: usize>(fields: [(&str, Option<Value>); N]) -> Value {
    let given = (fields.into_iter()).filter_map(|(name, value)| Some((name.to_owned(), value?)));
    Value::Object(given.collect())
}

/// The headers as Node gives them, where a header sent twice is a list.
fn headers(value: Option<&Value>) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in value?.as_object()? {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        let values = match value {
            Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
            other => other.as_str().into_iter().collect::<Vec<_>>(),
        };
        for value in values {
            headers.append(&name, HeaderValue::from_bytes(value.as_bytes()).ok()?);
        }
    }
    Some(headers)
}

fn headers_json(headers: &HeaderMap) -> Value {
    let names = headers.keys().map(|name| {
        let mut values: Vec<Value> = (headers.get_all(name).iter())
            .map(|value| json!(String::from_utf8_lossy(value.as_bytes())))
            .collect();
        let value = match values.len() {
            1 => values.remove(0),
            _ => Value::Array(values),
        };
        (name.to_string(), value)
    });
    Value::Object(names.collect())
}

fn authority(target: &DialAuthority) -> Value {
    json!({ "host": target.host, "port": target.port })
}

fn model_json(model: &TopLevelModel) -> Value {
    json!({ "decoded": model.decoded, "start": model.start, "end": model.end })
}

fn stream_event(value: Option<&Value>) -> Option<RcStreamEvent> {
    Some(RcStreamEvent {
        session: text_member(value?, "session")?,
        envelope: member(value?, "envelope")?.clone(),
    })
}

fn launch(value: Option<&Value>) -> Option<FrontDoorLaunch> {
    Some(FrontDoorLaunch {
        pid: whole(member(value?, "pid"))?,
        started_at: whole(member(value?, "startedAt"))?,
    })
}

fn exit_facts(value: Option<&Value>) -> Option<DoorExitFacts> {
    let facts = value?;
    Some(DoorExitFacts {
        tunnels: whole(member(facts, "tunnels"))?,
        live_sessions: whole(member(facts, "liveSessions")),
        protocol: whole(member(facts, "protocol"))?,
        uptime_seconds: whole(member(facts, "uptimeSeconds"))?,
    })
}

fn replacement(value: Option<&Value>) -> Option<String> {
    let facts = value?;
    let reason = match text_member(facts, "reason")?.as_str() {
        "restart-command" => ReplacementReason::RestartCommand,
        "update-restart" => ReplacementReason::UpdateRestart,
        "protocol-older" => ReplacementReason::ProtocolOlder,
        "probe-failed-restart" => ReplacementReason::ProbeFailedRestart,
        "probe-failed-idle" => ReplacementReason::ProbeFailedIdle,
        _ => return None,
    };
    let signal = match text_member(facts, "signal")?.as_str() {
        "SIGUSR2" => ReplacementSignal::SigUsr2,
        "SIGTERM" => ReplacementSignal::SigTerm,
        "SIGKILL" => ReplacementSignal::SigKill,
        _ => return None,
    };
    Some(replacement_line(ReplacementFacts {
        reason,
        signal,
        launcher_pid: whole(member(facts, "launcherPid"))?,
        launcher_protocol: whole(member(facts, "launcherProtocol"))?,
        door_pid: whole(member(facts, "doorPid"))?,
        door_protocol: whole(member(facts, "doorProtocol"))?,
        live_sessions: whole(member(facts, "liveSessions"))?,
    }))
}

fn status(value: Option<&Value>) -> Option<FrontDoorStatus> {
    let status = value?;
    let state = member(status, "state")?;
    let sessions = member(status, "sessions")?.as_array()?.iter();
    let socket = member(status, "headroomSocket").and_then(|socket| {
        let path = text_member(socket, "socketPath").map(HeadroomSocketTarget::SocketPath);
        path.or_else(|| text_member(socket, "refused").map(HeadroomSocketTarget::Refused))
    });
    Some(FrontDoorStatus {
        state: FrontDoorState {
            protocol: whole(member(state, "protocol")),
            supervisor_pid: whole(member(state, "supervisorPid")),
            port: whole(member(state, "port")),
            last_port: whole(member(state, "lastPort")),
            connect_port: whole(member(state, "connectPort")),
            last_connect_port: whole(member(state, "lastConnectPort")),
            direct_port: whole(member(state, "directPort")),
            last_direct_port: whole(member(state, "lastDirectPort")),
            last_error: text_member(state, "lastError"),
        },
        supervisor_alive: member(status, "supervisorAlive")?.as_bool()?,
        draining: (member(status, "draining")?.as_array()?.iter())
            .filter_map(|pid| whole(Some(pid)))
            .collect(),
        sessions: sessions
            .map(|session| {
                Some(FrontDoorSessionStatus {
                    pid: whole(member(session, "pid"))?,
                    started_at: whole(member(session, "startedAt"))?,
                    supervisor_pid: whole(member(session, "supervisorPid")),
                    alive: member(session, "alive")?.as_bool()?,
                })
            })
            .collect::<Option<_>>()?,
        headroom_socket: socket,
        log_path: text_member(status, "logPath")?,
        log_exists: member(status, "logExists")?.as_bool()?,
    })
}

fn listeners(value: Option<&Value>) -> Option<Vec<FrontDoorListenerReading>> {
    (value?.as_array()?.iter())
        .map(|reading| {
            Some(FrontDoorListenerReading {
                listener: match text_member(reading, "listener")?.as_str() {
                    "provider" => FrontDoorListenerKind::Provider,
                    _ => FrontDoorListenerKind::Connect,
                },
                port: whole(member(reading, "port"))?,
                ok: member(reading, "ok")?.as_bool()?,
                elapsed_ms: member(reading, "elapsedMs")?.as_f64()?,
                reason: text_member(reading, "reason"),
            })
        })
        .collect()
}

fn liveness(run: Option<&Value>, asked: Option<&Value>) -> Option<Value> {
    let run = PsRun {
        status: member(run?, "status")
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok()),
        stdout: text_member(run?, "stdout")?,
        stderr: text_member(run?, "stderr")?,
        error: text_member(run?, "error"),
    };
    let asked: Vec<u32> = (asked?.as_array()?.iter())
        .filter_map(|pid| whole(Some(pid)))
        .collect();
    let read = front_door_liveness_from_ps(&run, &asked);
    let unknown = (read.unknown.iter()).map(|(pid, reason)| (pid.to_string(), json!(reason)));
    Some(json!({ "doors": read.doors, "unknown": Value::Object(unknown.collect()) }))
}

fn question_json(question: &RcPendingQuestion) -> Value {
    let options = question.options.iter().map(|option| {
        given([
            ("label", Some(json!(option.label))),
            (
                "description",
                option.description.as_ref().map(|text| json!(text)),
            ),
        ])
    });
    given([
        ("question", Some(json!(question.question))),
        ("header", question.header.as_ref().map(|text| json!(text))),
        ("multiSelect", Some(json!(question.multi_select))),
        ("options", Some(options.collect())),
    ])
}

fn questions(value: Option<&Value>) -> Option<Vec<RcPendingQuestion>> {
    (value?.as_array()?.iter())
        .map(|question| {
            Some(RcPendingQuestion {
                question: text_member(question, "question")?,
                header: text_member(question, "header"),
                options: (member(question, "options")?.as_array()?.iter())
                    .map(|option| {
                        Some(RcQuestionOption {
                            label: text_member(option, "label")?,
                            description: text_member(option, "description"),
                        })
                    })
                    .collect::<Option<_>>()?,
                multi_select: member(question, "multiSelect")?.as_bool()?,
            })
        })
        .collect()
}

fn selections(value: Option<&Value>) -> Option<Vec<Vec<RcQuestionSelection>>> {
    let selection = |value: &Value| {
        Some(match value {
            Value::String(label) => RcQuestionSelection::Label(label.clone()),
            Value::Number(_) => RcQuestionSelection::Index(whole(Some(value))?),
            other => RcQuestionSelection::Text(text_member(other, "text")?),
        })
    };
    (value?.as_array()?.iter())
        .map(|chosen| chosen.as_array()?.iter().map(selection).collect())
        .collect()
}

fn write_result(result: RcWriteResult) -> Value {
    match result {
        RcWriteResult::Ok {
            sequence_nums,
            request_id,
        } => given([
            ("ok", Some(json!(true))),
            ("sequenceNums", Some(json!(sequence_nums))),
            ("requestId", request_id.map(Value::String)),
        ]),
        RcWriteResult::Err(failure) => json!({ "ok": false, "message": failure.message }),
    }
}

/// What a command prints, or the error it ends with instead.
fn printed<T: Into<Value>>(text: Result<T, CliError>) -> Value {
    text.map_or_else(|error| raised(&error.to_string()), Into::into)
}

pub(super) fn call(function: &str, args: &Args<'_>) -> Option<Value> {
    if function.starts_with("buildRc") {
        return payload(function, args);
    }
    Some(match function {
        "parseProviderPath" => or_undefined(
            parse_provider_path(args.text(0)?)
                .map(|(provider, path)| json!({ "provider": provider, "rest": path })),
        ),
        "parseDialAuthority" => match parse_dial_authority(args.text(0)?, whole(args.value(1))?) {
            Ok(target) => authority(&target),
            Err(refused) => json!({ "refusal": refused.refusal }),
        },
        "dialTargetOf" => match dial_target_of(args.text(0)?) {
            Ok((host, port)) => json!({ "host": host, "port": port }),
            Err(message) => raised(&message),
        },
        "capabilityFromProxyAuthorization" => {
            or_undefined(capability_from_proxy_authorization(args.text(0)?))
        }
        "connectProxyUrl" => json!(connect_proxy_url(whole(args.value(0))?, args.text(1)?)),
        "isLiveCapability" => {
            let live = texts(args.value(1))?;
            let live: Vec<&str> = live.iter().map(String::as_str).collect();
            json!(is_live_capability(args.text(0)?, &live))
        }
        "redactText" => json!(redact_text(args.text(0)?)),
        "redactBody" => json!(redact_body(args.text(0)?.as_bytes())),
        "redactHeaders" => Value::Object(redact_headers(&headers(args.value(0))?)),
        "canonicalRequestTarget" => or_undefined(canonical_request_target(args.text(0))),
        "isInterceptedHost" => json!(is_intercepted_host(args.text(0)?, &texts(args.value(1))?)),
        "parseConnectTarget" => {
            or_undefined(parse_connect_target(args.text(0)?).map(|target| authority(&target)))
        }
        "servedByPipeline" => json!(served_by_pipeline(args.text(0))),
        "declaredLength" => declared_length(&headers(args.value(0))?)
            .map_or_else(|| json!({ "$number": "NaN" }), |length| json!(length)),
        "withoutContentLength" => headers_json(&without_content_length(&headers(args.value(0))?)),
        "usageChangeEventOf" => {
            usage_change_event_of(&UsageSnapshot::from_json(args.value(0)?)?, args.text(1))
        }
        "lineageOf" => or_undefined(lineage_of(args.text(0)?.as_bytes()).map(|lineage| {
            given([
                ("ownKey", Some(json!(lineage.own_key))),
                ("parentKey", lineage.parent_key.map(Value::String)),
            ])
        })),
        "quotedForLog" => json!(quoted_for_log(args.text(0)?)),
        "requestClassOf" => or_undefined(request_class_of(&headers(args.value(0))?)),
        "isMessagesInferencePath" => json!(is_messages_inference_path(args.text(0)?)),
        "isMessagesRequest" => {
            let method = Method::from_bytes(args.text(0)?.as_bytes()).ok()?;
            json!(is_messages_request(&method, args.text(1)?))
        }
        "rcRateLimitInfoOf" => or_undefined(rc_rate_limit_info_of(&stream_event(args.value(0))?)),
        "rcQuestionsOfToolRequest" => {
            match rc_questions_of_tool_request(args.text(0).unwrap_or(""), args.value(1)) {
                RcQuestionParse::NotAskUserQuestion => undefined(),
                RcQuestionParse::Questions(asked) => {
                    json!({ "questions": asked.iter().map(question_json).collect::<Vec<_>>() })
                }
                RcQuestionParse::Invalid(reason) => json!({ "unanswerable": reason }),
            }
        }
        "resolveRcQuestionAnswers" => {
            match resolve_rc_question_answers(
                &questions(args.value(0))?,
                &selections(args.value(1))?,
            ) {
                Ok(answers) => json!({ "answers": answers }),
                Err(error) => json!({ "error": error }),
            }
        }
        "parseRcGoalOutput" => or_undefined(
            parse_rc_goal_output(args.text(0)?)
                .map(|goal| json!({ "goal": goal.map(|goal| goal.to_json()) })),
        ),
        "rcPersonTurnOf" => or_undefined(rc_person_turn_of(
            &stream_event(args.value(0))?,
            args.text(1)?,
        )),
        "isRcSessionFamilyPath" => json!(is_rc_session_family_path(args.text(0)?)),
        "rcSelfHostOfflineAnswer" => {
            let answer = rc_self_host_offline_answer(args.text(0)?);
            json!({ "status": answer.status, "body": answer.body })
        }
        "isRcSessionExchange" => json!(is_rc_session_exchange(args.text(0)?)),
        "rcExcerpt" => {
            let max = whole(args.value(1)).unwrap_or(RC_PENDING_SUMMARY_EXCERPT_CHARS);
            json!(rc_excerpt(args.text(0)?, max))
        }
        "parseRcStreamEnvelope" => {
            let event = args.value(0)?;
            or_undefined(parse_rc_stream_envelope(&SseParsedEvent {
                event: text_member(event, "event"),
                id: text_member(event, "id"),
                data: text_member(event, "data")?,
            }))
        }
        "isPrivateAddress" => json!(is_private_address(args.text(0)?)),
        "rcWebFetchAllowsPrivateFromEnv" => {
            json!(rc_web_fetch_allows_private_from_env(&text_map(
                args.value(0)
            )?))
        }
        "isRcPermissionMode" => json!(args.text(0).is_some_and(writes::is_rc_permission_mode)),
        "isRcContextUsageDetail" => {
            json!(args.text(0).is_some_and(writes::is_rc_context_usage_detail))
        }
        "isRcReadFileEncoding" => json!(args.text(0).is_some_and(writes::is_rc_read_file_encoding)),
        "rcSidebarSessionId" => json!(writes::rc_sidebar_session_id(args.text(0)?)),
        "rcEventWriteResultFromAnswer" => {
            let answer = writes::RcDialAnswer {
                status: whole(member(args.value(0)?, "status"))?,
                body: text_member(args.value(0)?, "body")?,
            };
            write_result(writes::rc_event_write_result_from_answer(
                &answer,
                args.text(1).map(str::to_owned),
            ))
        }
        "replacementLine" => json!(replacement(args.value(0))?),
        "retireLine" => json!(retire_line(
            whole(args.value(0))?,
            args.text(1)?,
            exit_facts(args.value(2))?
        )),
        "exitNowLine" => json!(exit_now_line(
            whole(args.value(0))?,
            exit_facts(args.value(1))?
        )),
        "handoverLine" => json!(handover_line(
            whole(args.value(0))?,
            exit_facts(args.value(1))?
        )),
        "alreadyRetiringLine" => json!(already_retiring_line(whole(args.value(0))?)),
        "alreadyHandingOverLine" => json!(already_handing_over_line(whole(args.value(0))?)),
        "encodedRequestMessage" => or_undefined(encoded_request_message(
            &headers(args.value(0))?,
            args.text(1),
        )),
        "isEncoded" => json!(is_encoded(&headers(args.value(0))?)),
        "identifyRequest" => identified(&headers(args.value(0))?),
        "internalHeaderValue" => or_undefined(internal_header_value(
            &headers(args.value(0))?,
            args.text(1)?,
        )),
        "launchKeyOf" => json!(launch_key_of(launch(args.value(0))?)),
        "sessionRecordName" => json!(session_record_name(whole(args.value(0))?)),
        "isSessionRecordName" => json!(is_session_record_name(args.text(0)?)),
        "formatFrontDoorStatus" => {
            json!(format_front_door_status(
                &status(args.value(0))?,
                args.text(1)?
            ))
        }
        "formatFrontDoorListeners" => {
            json!(format_front_door_listeners(&listeners(args.value(0))?))
        }
        "frontDoorLivenessFromPs" => liveness(args.value(0), args.value(1))?,
        "topLevelModel" => {
            or_undefined(top_level_model(args.text(0)?.as_bytes()).map(|model| model_json(&model)))
        }
        "topLevelModels" => {
            let models = top_level_models(args.text(0)?.as_bytes());
            models.iter().map(model_json).collect()
        }
        "hasSeveralTopLevelModels" => json!(has_several_top_level_models(args.text(0)?.as_bytes())),
        "respawnDelayMs" => json!(respawn_delay_ms(whole(args.value(0))?)),
        "ipBytes" => match ip_bytes(args.text(0)?) {
            Ok(bytes) => json!(bytes),
            Err(error) => raised(&error.to_string()),
        },
        "formatRcSessionList" => printed(cli::lines_of_session_list(args.value(0)?.as_array()?)),
        "formatRcPendingList" => printed(cli::lines_of_pending(args.value(0)?.as_array()?)),
        "formatRcSessionStatus" => printed(cli::lines_of_statuses(args.value(0)?.as_array()?)),
        "formatRcRateLimitInfo" => printed(cli::rate_limit_words(args.value(0)?)),
        "formatRcStreamEvent" => printed(cli::stream_line(args.value(0)?)),
        "formatRcSessionEvent" => printed(cli::session_event_line(args.value(0)?)),
        "parseRcChoiceFlags" => {
            match cli::parse_choice_flags(&texts(args.value(0))?, &texts(args.value(1))?) {
                Ok(choices) => json!({ "choices": choices }),
                Err(error) => json!({ "error": error }),
            }
        }
        _ => return None,
    })
}

fn identified(headers: &HeaderMap) -> Value {
    let read = identify_request(headers);
    let session = read.session;
    let text = |value: Option<String>| value.map(Value::String);
    json!({
        "session": given([
            ("identity", text(session.identity)),
            ("sessionId", text(session.session_id)),
            ("provider", text(session.provider)),
            ("headroom", Some(json!(session.headroom))),
            ("projectId", text(session.project_id)),
            ("launch", session.launch.map(|launch| json!({ "pid": launch.pid, "startedAt": launch.started_at }))),
            ("selfHosted", session.self_hosted.then(|| json!(true))),
        ]),
        "forwardableHeaders": headers_json(&read.forwardable_headers),
    })
}

fn payload(function: &str, args: &Args<'_>) -> Option<Value> {
    Some(match function {
        "buildRcKeepAlivePayload" => writes::build_rc_keep_alive_payload(),
        "buildRcEventWriteBody" => writes::build_rc_event_write_body(args.value(0)?.clone()),
        "buildRcMarkReadBody" => writes::build_rc_mark_read_body(args.text(0)),
        "buildRcUserMessagePayload" => {
            writes::build_rc_user_message_payload(args.text(0)?, args.text(1)?, args.text(2)?)
        }
        "buildRcControlRequestPayload" => {
            writes::build_rc_control_request_payload(args.text(0)?, args.value(1)?.clone())
        }
        "buildRcInterruptPayload" => writes::build_rc_interrupt_payload(args.text(0)?),
        "buildRcSetModelPayload" => {
            writes::build_rc_set_model_payload(args.text(0)?, args.text(1)?)
        }
        "buildRcSetPermissionModePayload" => {
            writes::build_rc_set_permission_mode_payload(args.text(0)?, args.text(1)?)
        }
        "buildRcEndSessionPayload" => {
            writes::build_rc_end_session_payload(args.text(0)?, args.text(1))
        }
        "buildRcGetUsagePayload" => writes::build_rc_get_usage_payload(args.text(0)?, args.flag(1)),
        "buildRcGetContextUsagePayload" => {
            writes::build_rc_get_context_usage_payload(args.text(0)?, args.text(1))
        }
        "buildRcReadFilePayload" => {
            let options = args.value(2).map(|options| RcReadFileOptions {
                max_bytes: whole(member(options, "maxBytes")),
                encoding: text_member(options, "encoding"),
            });
            writes::build_rc_read_file_payload(args.text(0)?, args.text(1)?, options.as_ref())
        }
        "buildRcFileSuggestionsPayload" => {
            writes::build_rc_file_suggestions_payload(args.text(0)?, args.text(1)?)
        }
        "buildRcMcpStatusPayload" => writes::build_rc_mcp_status_payload(args.text(0)?),
        "buildRcMcpReconnectPayload" => {
            writes::build_rc_mcp_reconnect_payload(args.text(0)?, args.text(1)?)
        }
        "buildRcMcpAuthenticatePayload" => {
            writes::build_rc_mcp_authenticate_payload(args.text(0)?, args.text(1)?, args.text(2)?)
        }
        "buildRcMcpOAuthCallbackUrlPayload" => writes::build_rc_mcp_oauth_callback_url_payload(
            args.text(0)?,
            args.text(1)?,
            args.text(2)?,
        ),
        _ => return None,
    })
}
