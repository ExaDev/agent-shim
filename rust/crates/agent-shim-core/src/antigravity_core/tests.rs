use std::collections::BTreeMap;

use serde_json::json;

use crate::codex_core::anthropic::parse_messages_request;

use super::quota::{
    AntigravityQuotaBucket, AntigravityQuotaMap, AntigravityQuotaParams, age_quota_map,
    antigravity_family_buckets, antigravity_quota_exhaustion, antigravity_quota_pressure,
    parse_agy_credential_envelope, parse_quota_exhaustion, parse_quota_summary_response,
    parse_retry_after_default_seconds, quota_with_exhaustions, select_antigravity_buckets,
    unified_antigravity_quota_headers,
};
use super::recursive_schema::relax_rejected_recursive_property;
use super::relay::{AntigravityRelay, render_sse_frame};
use super::signatures::{SignatureStore, UNVERIFIED_THOUGHT_SIGNATURE};
use super::translate::{
    AntigravityMode, AntigravityRouting, CCPA_ENDPOINT, build_cloud_headers,
    build_cloud_request_body, build_cloud_url, map_effort, map_model, parse_cloud_sse_line,
    resolve_antigravity_config, short_tool_name, translate_request,
};

#[test]
fn antigravity_translation_signatures_and_relay_round_trip() {
    let cfg = resolve_antigravity_config(Some(&json!({
        "degradeDownTiers": true,
        "effort": "high",
        "models": { "fast": ["gemini-3.8-flash-high"] }
    })));
    assert_eq!(cfg.mode, AntigravityMode::Cloud);
    assert_eq!(map_model("fast", &cfg), vec!["gemini-3.8-flash-high"]);
    assert_eq!(
        map_model("claude-opus-4-6-thinking", &cfg),
        vec!["claude-opus-4-6-thinking"]
    );

    let mut quota = AntigravityQuotaMap::new();
    quota.insert(
        "claude-5h".to_owned(),
        AntigravityQuotaBucket {
            remaining_fraction: Some(0.0),
            reset_in_seconds: Some(120.0),
        },
    );
    quota.insert(
        "claude-weekly".to_owned(),
        AntigravityQuotaBucket {
            remaining_fraction: Some(0.8),
            reset_in_seconds: Some(86_400.0),
        },
    );
    quota.insert(
        "gemini-argon-wtu-weekly".to_owned(),
        AntigravityQuotaBucket {
            remaining_fraction: Some(0.9),
            reset_in_seconds: Some(86_400.0),
        },
    );

    let mut signatures = SignatureStore::new();
    signatures.remember("call_signed", "sig-abc");

    let req = parse_messages_request(&json!({
        "model": "claude-opus-4-5",
        "system": "x-anthropic-billing-header:a=b\nSystem text",
        "messages": [
            { "role": "user", "content": "Run" },
            {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "call_signed", "name": "my-tool", "input": {} },
                    { "type": "tool_use", "id": "call_unsigned", "name": "other-tool", "input": {} }
                ]
            },
            {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "call_signed", "content": "ok" }]
            }
        ],
        "tools": [{ "name": "my-tool", "description": "demo" }],
        "output_config": { "effort": "max" }
    }))
    .unwrap();

    assert_eq!(map_effort(&req, &cfg), Some(32768));
    let translated = translate_request(
        &req,
        &cfg,
        Some(&AntigravityRouting {
            quota: Some(&quota),
            now_ms: 1_700_000_000_000.0,
            previous: None,
        }),
        Some(&signatures),
    );
    // Opus degrades past exhausted claude-opus-5-5-high to gemini-4-argon-high!
    assert_eq!(translated.model, "gemini-4-argon-high");
    assert_eq!(
        translated.request["contents"][1]["parts"][0]["functionCall"]["name"],
        json!("my_tool")
    );
    assert_eq!(
        translated.request["contents"][1]["parts"][0]["thoughtSignature"],
        json!("sig-abc")
    );
    assert_eq!(
        translated.request["contents"][1]["parts"][1]["thoughtSignature"],
        json!(UNVERIFIED_THOUGHT_SIGNATURE)
    );

    // Relay translates Gemini chunks back to Anthropic frames & remembers new signature
    let mut relay = AntigravityRelay::new(
        translated.model.clone(),
        translated.tool_names.clone(),
        "msg_1".to_owned(),
    );
    let mut next_idx = 0usize;
    let mut id_gen = || {
        next_idx += 1;
        format!("tc_{next_idx}")
    };
    let line = r#"data: {"response":{"candidates":[{"content":{"parts":[{"text":"hi"},{"functionCall":{"name":"my_tool","args":{"n":1}},"thoughtSignature":"sig-new"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":50,"cachedContentTokenCount":10,"candidatesTokenCount":5}}}"#;
    let chunk = parse_cloud_sse_line(line).unwrap();
    let step = relay.push_chunk(&chunk, Some(&mut signatures), &mut id_gen);
    assert!(step.done);
    assert_eq!(signatures.get("tc_1"), Some("sig-new"));
    let msg = relay.message();
    assert_eq!(msg["content"][1]["name"], json!("my-tool"));
    assert_eq!(msg["usage"]["input_tokens"], json!(40));
    assert!(render_sse_frame(&step.frames[0]).contains("event: message_start"));

    // Cloud URL/headers/body & short_tool_name
    assert!(
        build_cloud_url(&cfg, "gemini-4-argon-high").contains("v1internal:streamGenerateContent")
    );
    let hdrs = build_cloud_headers("tok", false, Some(CCPA_ENDPOINT));
    assert!(hdrs.contains_key("User-Agent"));
    assert!(
        build_cloud_request_body(&cfg, "gemini-4-argon-high", &translated.request, "req-1")
            .contains("aicode-consumers")
    );
    let mut dummy = BTreeMap::new();
    assert_eq!(short_tool_name(&"a-".repeat(40), &mut dummy).len(), 64);
}

#[test]
fn quota_helpers_agy_envelope_and_recursive_schema_relaxation() {
    let mut quota = AntigravityQuotaMap::new();
    quota.insert(
        "gemini-5h".to_owned(),
        AntigravityQuotaBucket {
            remaining_fraction: Some(0.0),
            reset_in_seconds: Some(1800.0),
        },
    );
    quota.insert(
        "3p-weekly".to_owned(),
        AntigravityQuotaBucket {
            remaining_fraction: Some(0.5),
            reset_in_seconds: Some(86_400.0),
        },
    );
    assert_eq!(antigravity_family_buckets(&quota).len(), 2);
    assert!(
        select_antigravity_buckets(&quota, Some("gemini-3.8-flash"))
            .five_hour
            .is_some()
    );
    assert!(antigravity_quota_pressure(Some(&quota), "claude-sonnet-5-5").is_some());
    let ex =
        antigravity_quota_exhaustion(Some(&quota), Some("gemini-3.8-flash"), 1_700_000_000_000.0)
            .unwrap();
    assert_eq!(ex.exhausted_windows.len(), 1);
    let hdrs = unified_antigravity_quota_headers(&AntigravityQuotaParams {
        quota: Some(&quota),
        rejected: true,
        now_ms: 1_700_000_000_000.0,
        model: Some("gemini-3.8-flash"),
    });
    assert_eq!(
        hdrs.get("x-should-retry").map(String::as_str),
        Some("false")
    );

    let learned = parse_quota_exhaustion(
        r#"{"error":{"details":[{"reason":"QUOTA_EXHAUSTED","metadata":{"model":"gemini-3.8-flash","quotaResetTimeStamp":"2026-12-16T01:00:00Z"}}]}}"#,
        0.0,
    )
    .unwrap();
    let merged = quota_with_exhaustions(
        None,
        &BTreeMap::from([(learned.model, 200_000.0)]),
        100_000.0,
    )
    .unwrap();
    assert_eq!(merged["gemini-5h"].remaining_fraction, Some(0.0));
    assert!(
        age_quota_map(&merged, 30_000.0)["gemini-5h"]
            .reset_in_seconds
            .unwrap()
            < 75.0
    );
    assert_eq!(
        parse_retry_after_default_seconds(Some("Wed, 16 Dec 2026 00:01:00 GMT"), parse_iso_test()),
        60
    );

    let summary = parse_quota_summary_response(
        &json!({
            "groups": [{
                "buckets": [{
                    "bucketId": "gemini-5h",
                    "remainingFraction": 0.75,
                    "resetTime": "2026-12-16T01:00:00Z"
                }]
            }]
        }),
        parse_iso_test(),
    )
    .unwrap();
    assert_eq!(summary["gemini-5h"].remaining_fraction, Some(0.75));

    // Base64 keyring envelope: {"token":{"access_token":"agy_tok","expiry":"2026-12-16T01:00:00Z"}}
    let env_json = r#"{"token":{"access_token":"agy_tok","expiry":"2026-12-16T01:00:00Z"}}"#;
    let b64 = encode_std_b64(env_json.as_bytes());
    let env = parse_agy_credential_envelope(&format!("go-keyring-base64:{b64}")).unwrap();
    assert_eq!(env.token, "agy_tok");

    // Recursive schema relaxation
    let req = json!({
        "tools": [{
            "functionDeclarations": [{
                "name": "nested",
                "parametersJsonSchema": {
                    "$defs": {
                        "Node": {
                            "type": "object",
                            "required": ["child"],
                            "properties": {
                                "child": { "$ref": "#/$defs/Node" }
                            }
                        }
                    }
                }
            }]
        }]
    });
    let err_body = json!({
        "error": { "message": "Invalid schema: ref loop of required fields was found at $defs.Node.properties.child" }
    })
    .to_string();
    let relaxed = relax_rejected_recursive_property(&req, &err_body).expect("relaxed");
    let node =
        &relaxed["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["$defs"]["Node"];
    assert!(node["required"].as_array().unwrap().is_empty());
    assert!(
        node["properties"]["child"]["description"]
            .as_str()
            .unwrap()
            .contains("required by the original tool schema")
    );
}

fn parse_iso_test() -> f64 {
    crate::iso_time::parse_iso_ms("2026-12-16T00:00:00Z").unwrap()
}

fn encode_std_b64(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TBL[((triple >> 18) & 0x3F) as usize]));
        out.push(char::from(TBL[((triple >> 12) & 0x3F) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(TBL[((triple >> 6) & 0x3F) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(TBL[(triple & 0x3F) as usize])
        } else {
            '='
        });
    }
    out
}
