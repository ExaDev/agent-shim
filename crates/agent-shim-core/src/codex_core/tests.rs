use std::collections::BTreeMap;

use serde_json::json;

use super::anthropic::{is_count_tokens_request, parse_messages_request};
use super::auth::{
    catalogue_credential_fingerprint, cli_catalogue_fingerprint, credentials_of_auth,
    merge_refreshed_tokens, parse_catalogue_binding, parse_codex_auth_file, parse_token_grant,
    refresh_token_of_auth, saved_catalogue_fingerprint,
};
use super::events::{
    CodexErrorDetail, CodexEvent, SseJsonParser, parse_codex_error_envelope, parse_codex_event,
};
use super::identity::{
    CODEX_AMBIENT_CREDENTIALS, CodexAccount, CodexCredentialGuardResult, canonical_codex_home,
    codex_categories, codex_credential_guard, parse_codex_account_read,
    parse_codex_initialize_result, parse_codex_rate_limits_read,
};
use super::quota::{
    build_usage_snapshot, quota_headers, retry_after_seconds, unified_quota_headers,
};
use super::relay::{CodexRelay, render_sse_frame};
use super::translate::{
    CODEX_TOOL_NAME_LIMIT, CodexEffort, CodexLogin, map_effort, map_model, resolve_codex_config,
    short_tool_name, translate_request,
};

#[test]
fn anthropic_request_translator_handles_system_tools_images_and_shortening() {
    let long_tool = format!("mcp__very_long_server_name__{}", "a".repeat(50));
    let raw = json!({
        "model": "claude-sonnet-4-5",
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header:foo=bar" },
            { "type": "text", "text": "Follow instructions." },
            { "type": "cache_control", "ephemeral": true }
        ],
        "messages": [
            {
                "role": "system",
                "content": "Background context"
            },
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "Hi" },
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "QUJD" } },
                    { "type": "tool_result", "tool_use_id": "call_1", "content": [{ "type": "image" }, { "type": "text", "text": "done" }] }
                ]
            },
            {
                "role": "assistant",
                "content": [
                    { "type": "thinking", "thinking": "secret" },
                    { "type": "tool_use", "id": "call_2", "name": long_tool, "input": { "x": 1 } }
                ]
            }
        ],
        "tools": [
            { "type": "web_search_20250305", "name": "web_search", "allowed_domains": ["example.com"] },
            { "name": long_tool, "description": "Long tool" }
        ],
        "tool_choice": { "type": "tool", "name": "web_search" },
        "metadata": { "user_id": "sess-123" },
        "output_config": {
            "effort": "high",
            "format": { "type": "json_schema", "schema": { "type": "object" } }
        }
    });

    assert!(is_count_tokens_request(&raw));
    let parsed = parse_messages_request(&raw).expect("valid Anthropic request");
    let cfg = resolve_codex_config(None);
    assert_eq!(map_model("gpt-5.4", &cfg), "gpt-5.4");
    assert_eq!(map_model("claude-haiku-4-5", &cfg), "gpt-5.6-luna");
    assert_eq!(map_effort(&parsed, &cfg), CodexEffort::High);

    let translated = translate_request(&parsed, &cfg);
    assert_eq!(translated.request["model"], json!("gpt-5.6-terra"));
    assert_eq!(
        translated.request["instructions"],
        json!("Follow instructions.")
    );
    assert_eq!(translated.request["prompt_cache_key"], json!("sess-123"));
    assert_eq!(
        translated.request["include"],
        json!(["web_search_call.action.sources"])
    );
    assert_eq!(
        translated.request["tool_choice"]["type"],
        json!("allowed_tools")
    );
    assert_eq!(translated.tool_names.len(), 1);
    let (short, orig) = translated.tool_names.iter().next().unwrap();
    assert_eq!(orig, &long_tool);
    assert!(short.len() <= CODEX_TOOL_NAME_LIMIT);
    let mut map2 = BTreeMap::new();
    assert_eq!(short_tool_name(&long_tool, &mut map2), *short);
}

#[test]
fn sse_byte_parser_and_relay_handle_utf8_splits_and_web_search() {
    let mut parser = SseJsonParser::new();
    let payload1 = b"event: foo\r\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\r\n\r\ndata: {\"type\":\"response.output_item.added\",";
    let e1 = parser.push(payload1);
    assert_eq!(e1.len(), 1);
    assert_eq!(
        parser
            .push(b"\"output_index\":0,\"item\":{\"type\":\"message\"}}\n\n")
            .len(),
        1
    );

    let text_part =
        "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"café";
    let text_bytes = text_part.as_bytes();
    let split = text_bytes.len() - 1; // split inside UTF-8 'é'
    assert!(parser.push(&text_bytes[..split]).is_empty());
    let mut rest = text_bytes[split..].to_vec();
    rest.extend_from_slice(b"\"}\n\n");
    let e_delta = parser.push(&rest);
    assert_eq!(e_delta.len(), 1);
    assert_eq!(e_delta[0]["delta"], json!("café"));

    // Build full relay sequence
    let mut names = BTreeMap::new();
    names.insert("short_fn".to_owned(), "original_long_fn".to_owned());
    let mut relay = CodexRelay::new("claude-sonnet-4-5".to_owned(), names);
    let mut next_id = 0usize;
    let mut gen_id = || {
        next_id += 1;
        format!("fb_{next_id}")
    };

    let events = vec![
        parse_codex_event(&e1[0]).unwrap(),
        parse_codex_event(&json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": { "type": "message" }
        }))
        .unwrap(),
        parse_codex_event(&e_delta[0]).unwrap(),
        parse_codex_event(&json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": { "type": "message", "content": [{ "annotations": [{ "url": "https://ex.test", "title": "Ex" }] }] }
        }))
        .unwrap(),
        parse_codex_event(&json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": { "type": "function_call", "call_id": "call_a", "name": "short_fn" }
        }))
        .unwrap(),
        parse_codex_event(&json!({
            "type": "response.function_call_arguments.delta",
            "output_index": 1,
            "delta": "{\"k\":1}"
        }))
        .unwrap(),
        parse_codex_event(&json!({
            "type": "response.output_item.done",
            "output_index": 1
        }))
        .unwrap(),
        parse_codex_event(&json!({
            "type": "response.output_item.done",
            "output_index": 2,
            "item": { "type": "web_search_call", "id": "ws_1", "action": { "sources": [{ "url": "https://ex.test" }] } }
        }))
        .unwrap(),
        CodexEvent::ResponseCompleted {
            response_id: Some("resp_1".to_owned()),
            status: Some("completed".to_owned()),
            usage: Some(super::events::ResponsesUsage {
                input_tokens: 100,
                output_tokens: 25,
                cached_tokens: 30,
                cache_write_tokens: 10,
            }),
        },
    ];

    let mut completed = None;
    let mut wire = String::new();
    for ev in &events {
        let step = relay.push(ev, &mut gen_id);
        for frame in &step.frames {
            wire.push_str(&render_sse_frame(frame));
        }
        if step.completed.is_some() {
            completed = step.completed;
        }
    }
    let done = completed.expect("completed");
    assert_eq!(done.message["stop_reason"], json!("tool_use"));
    assert_eq!(done.message["usage"]["input_tokens"], json!(60));
    assert_eq!(done.message["usage"]["cache_read_input_tokens"], json!(30));
    assert_eq!(
        done.message["content"][1]["name"],
        json!("original_long_fn")
    );
    assert_eq!(
        done.message["content"][2]["content"][0]["title"],
        json!("Ex")
    );
    assert!(wire.contains("event: message_start\n"));
    assert!(wire.contains("event: message_stop\n"));
}

#[test]
fn quota_headers_auth_merge_app_server_schemas_and_guard() {
    let mut upstream = BTreeMap::new();
    upstream.insert("X-Codex-Plan-Type".to_owned(), "pro".to_owned());
    upstream.insert(
        "x-codex-primary-window-minutes".to_owned(),
        "300".to_owned(),
    );
    upstream.insert("x-codex-primary-used-percent".to_owned(), "25".to_owned());
    upstream.insert(
        "x-codex-primary-reset-at".to_owned(),
        "1700003600".to_owned(),
    );
    upstream.insert(
        "x-codex-secondary-window-minutes".to_owned(),
        "10080".to_owned(),
    );
    upstream.insert("x-codex-secondary-used-percent".to_owned(), "50".to_owned());
    upstream.insert(
        "x-codex-secondary-reset-at".to_owned(),
        "1700500000".to_owned(),
    );

    let fwd = quota_headers(&upstream);
    assert_eq!(
        fwd.get("x-codex-plan-type").map(String::as_str),
        Some("pro")
    );

    let err = parse_codex_error_envelope(&json!({
        "error": { "message": "quota hit", "resets_in_seconds": 12.2 }
    }))
    .unwrap();
    let unified = unified_quota_headers(&upstream, true, Some(&err));
    assert_eq!(
        unified
            .get("anthropic-ratelimit-unified-status")
            .map(String::as_str),
        Some("rejected")
    );
    assert_eq!(
        unified
            .get("anthropic-ratelimit-unified-5h-utilization")
            .map(String::as_str),
        Some("0.25")
    );
    assert_eq!(
        unified
            .get("anthropic-ratelimit-unified-reset")
            .map(String::as_str),
        Some("1700003600")
    );
    assert_eq!(retry_after_seconds(&upstream, Some(&err)), Some(13));
    let snap = build_usage_snapshot(
        &upstream,
        Some(&CodexErrorDetail::default()),
        1_700_000_000_000.0,
    )
    .unwrap();
    assert_eq!(snap["five_hour"]["used_percentage"], json!(25.0));

    // Auth merge preserves unknown keys
    let auth = parse_codex_auth_file(
        r#"{"tokens":{"access_token":"tok1","refresh_token":"rt1"},"extra":42}"#,
        "/home/u/.codex/auth.json",
    )
    .unwrap();
    assert_eq!(refresh_token_of_auth(&auth), Some("rt1"));
    let grant =
        parse_token_grant(&json!({"access_token": "tok2", "refresh_token": "rt2"})).unwrap();
    let merged = merge_refreshed_tokens(&auth, &grant, "2026-12-16T00:00:00.000Z");
    assert_eq!(merged["extra"], json!(42));
    assert_eq!(credentials_of_auth(&merged).unwrap().access_token, "tok2");

    // Catalogue fingerprint & bindings
    assert_eq!(
        catalogue_credential_fingerprint(true, "t", Some("a")).len(),
        64
    );
    assert!(
        parse_catalogue_binding(Some(r#"{"fingerprint":"a","source":"b","revision":"c"}"#))
            .is_some()
    );
    assert!(cli_catalogue_fingerprint(None).unwrap().is_none());
    let env_home = BTreeMap::new();
    let read_auth = |_: &str| Ok(Some(merged.to_string()));
    assert!(
        saved_catalogue_fingerprint(
            CodexLogin::CodexCli,
            "/p/siwc.json",
            &env_home,
            "/home/u",
            &read_auth
        )
        .unwrap()
        .is_some()
    );

    // Guard & app-server schemas
    assert_eq!(CODEX_AMBIENT_CREDENTIALS.len(), 5);
    assert!(codex_categories()["settings"].is_array());
    assert_eq!(canonical_codex_home(&env_home, "/home/u"), "/home/u/.codex");
    let mut bad_env = BTreeMap::new();
    bad_env.insert("OPENAI_API_KEY".to_owned(), "sk-test".to_owned());
    assert!(matches!(
        codex_credential_guard(&bad_env, false).unwrap(),
        CodexCredentialGuardResult::Refused { .. }
    ));
    let init = parse_codex_initialize_result(&json!({ "userAgent": "codex-cli/0.160.0" })).unwrap();
    assert_eq!(init.user_agent, "codex-cli/0.160.0");
    let acct = parse_codex_account_read(&json!({
        "account": { "type": "chatgpt", "email": "u@ex.test", "planType": "plus" },
        "requiresOpenaiAuth": false
    }))
    .unwrap();
    assert!(matches!(acct.account, Some(CodexAccount::Chatgpt { .. })));
    let limits = parse_codex_rate_limits_read(&json!({
        "rateLimits": { "primary": { "usedPercent": 15, "windowDurationMins": 300 } }
    }))
    .unwrap();
    assert_eq!(limits.rate_limits.primary.unwrap().used_percent, 15.0);
}

#[test]
fn the_ambient_credential_variable_is_read_only_when_it_decides() {
    let env = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "made-up".to_owned()),
        (
            "AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL".to_owned(),
            "maybe".to_owned(),
        ),
    ]);
    assert_eq!(
        codex_credential_guard(&env, true),
        Ok(CodexCredentialGuardResult::Ok)
    );
    assert!(codex_credential_guard(&env, false).is_err());
}

const FIVE_HOUR_RESET: &str = "1700003600";
const SEVEN_DAY_RESET: &str = "1700500000";

/// The headers of an account whose slots each hold a window of `minutes`, spent by `used` per cent and lifting at `reset`.
fn windows(slots: &[(&str, &str, &str, &str)]) -> BTreeMap<String, String> {
    slots
        .iter()
        .flat_map(|(slot, minutes, used, reset)| {
            [
                (format!("x-codex-{slot}-window-minutes"), *minutes),
                (format!("x-codex-{slot}-used-percent"), *used),
                (format!("x-codex-{slot}-reset-at"), *reset),
            ]
        })
        .map(|(name, value)| (name, value.to_owned()))
        .collect()
}

#[test]
fn quota_windows_are_told_apart_by_their_length_and_stated_as_fractions() {
    let unified =
        |upstream: &BTreeMap<String, String>, rejected: bool, error: Option<&CodexErrorDetail>| {
            json!(unified_quota_headers(upstream, rejected, error))
        };
    let both = json!({
        "anthropic-ratelimit-unified-status": "allowed",
        "anthropic-ratelimit-unified-5h-utilization": "0.61",
        "anthropic-ratelimit-unified-5h-reset": FIVE_HOUR_RESET,
        "anthropic-ratelimit-unified-7d-utilization": "0.09",
        "anthropic-ratelimit-unified-7d-reset": SEVEN_DAY_RESET,
        "anthropic-ratelimit-unified-reset": FIVE_HOUR_RESET,
    });
    for (five_hour, seven_day) in [("primary", "secondary"), ("secondary", "primary")] {
        let upstream = windows(&[
            (five_hour, "300", "61", FIVE_HOUR_RESET),
            (seven_day, "10080", "9", SEVEN_DAY_RESET),
        ]);
        assert_eq!(unified(&upstream, false, None), both);
        assert_eq!(
            build_usage_snapshot(&upstream, None, 1_700_000_000_000.0),
            Some(json!({
                "updated_at": "2023-11-14T22:13:20.000Z",
                "five_hour": { "used_percentage": 61.0, "resets_at": "2023-11-14T23:13:20.000Z" },
                "seven_day": { "used_percentage": 9.0, "resets_at": "2023-11-20T17:06:40.000Z" },
            }))
        );
    }

    let weekly = windows(&[("primary", "10080", "40", SEVEN_DAY_RESET)]);
    assert_eq!(
        unified(&weekly, false, None),
        json!({
            "anthropic-ratelimit-unified-status": "allowed",
            "anthropic-ratelimit-unified-7d-utilization": "0.4",
            "anthropic-ratelimit-unified-7d-reset": SEVEN_DAY_RESET,
            "anthropic-ratelimit-unified-reset": SEVEN_DAY_RESET,
        })
    );
    let snapshot = build_usage_snapshot(&weekly, None, 1_700_000_000_000.0).expect("a snapshot");
    assert!(snapshot.get("five_hour").is_none());
    assert_eq!(snapshot["seven_day"]["used_percentage"], 40.0);

    let allowed = json!({ "anthropic-ratelimit-unified-status": "allowed" });
    let daily = windows(&[("primary", "1440", "50", FIVE_HOUR_RESET)]);
    for upstream in [daily, BTreeMap::new()] {
        assert_eq!(unified(&upstream, false, None), allowed);
        assert!(build_usage_snapshot(&upstream, None, 1_700_000_000_000.0).is_none());
    }
}

#[test]
fn a_refusal_whose_headers_describe_no_window_has_used_up_the_week() {
    let error = parse_codex_error_envelope(&json!({
        "error": { "message": "usage limit", "resets_at": 1_700_500_000 }
    }))
    .expect("an error");
    assert_eq!(
        json!(unified_quota_headers(&BTreeMap::new(), true, Some(&error))),
        json!({
            "anthropic-ratelimit-unified-status": "rejected",
            "anthropic-ratelimit-unified-7d-utilization": "1",
            "anthropic-ratelimit-unified-7d-reset": SEVEN_DAY_RESET,
            "anthropic-ratelimit-unified-reset": SEVEN_DAY_RESET,
        })
    );
}
