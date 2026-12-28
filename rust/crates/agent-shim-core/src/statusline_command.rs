//! The `statusline` command: reads the client's payload, adds what the door knows, and draws the line or hands the enriched payload to the renderer the environment names.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::cascade_loader::{
    read_global_models_over_ports, statusline_settings_from_cascade_tolerant,
};
use crate::config_parse::parse_identity;
use crate::config_store::strip_unknown_keys_and_parse;
use crate::cost::{prices_from_models_config, read_door_cost_usd_from_ports};
use crate::enrich::{EnrichParams, enrich_statusline_payload, identity_of};
use crate::headroom::{
    HeadroomGet, SocketTrust, fetch_headroom_session_stats, headroom_session_id_of,
    headroom_socket_target, headroom_target_of,
};
use crate::names::is_stored_name;
use crate::path_join::join_path;
use crate::paths::LayoutPaths;
use crate::payload::parse_client_payload;
use crate::ports::Ports;
use crate::render::{RenderInput, render_statusline_block, widths_of};
use crate::statusline_settings::{check_layer_issues, resolve_statusline};
use crate::usage_store::{
    is_identity_directory_id, last_main_loop_record, read_account_metadata,
    read_account_metadata_file, read_usage_snapshot,
};

/// The variable whose value is a layer of settings that replaces the files'.
const STATUSLINE_VARIABLE: &str = "AGENT_SHIM_STATUSLINE";

/// How far back the statusline looks for the session's last served target: long enough that an idle session still shows its last routing, short enough that the records read stay few.
const ROUTED_TARGET_LOOKBACK_MS: f64 = 3_600_000.0;

/// What the command needs from the machine beyond reading files.
pub struct Machine<'a> {
    pub ports: &'a dyn Ports,
    pub headroom: &'a dyn HeadroomGet,
    pub socket_trust: &'a dyn SocketTrust,
    /// Writes an instant as a wall-clock time in the machine's locale and zone.
    pub wall_clock: &'a dyn Fn(f64, f64, bool, &str) -> String,
    /// How much of the machine's memory is in use and how much it has, read only when a row asks for it.
    pub memory_use: &'a dyn Fn() -> Option<(f64, f64)>,
    /// Whether a text names a time zone the machine knows.
    pub is_time_zone: &'a dyn Fn(&str) -> bool,
    /// The registered name of the provider whose display name is given, saying on standard error which provider files cannot be used.
    pub provider_name_of: &'a dyn Fn(&str) -> Option<String>,
}

/// The session id the launcher put in the custom headers, as `x-agent-shim-session: <id>` anywhere in the value, matched without regard to case.
fn session_header_of(env: &BTreeMap<String, String>) -> Option<String> {
    let headers = env.get("ANTHROPIC_CUSTOM_HEADERS")?;
    let lowered = headers.to_ascii_lowercase();
    let marker = "x-agent-shim-session:";
    let mut from = 0;
    while let Some(found) = lowered[from..].find(marker) {
        let start = from + found + marker.len();
        let rest = headers[start..].trim_start_matches(crate::sanitise::is_js_space);
        let id: String = rest
            .chars()
            .take_while(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '@' | '.' | '_' | '-')
            })
            .collect();
        if !id.is_empty() {
            return Some(id);
        }
        from = start;
    }
    None
}

/// Whether `payload` originated from the Antigravity CLI (`product == "antigravity"`).
#[must_use]
pub fn is_antigravity_payload(payload: &Value) -> bool {
    payload.get("product").and_then(Value::as_str) == Some("antigravity")
}

/// Whether the Antigravity CLI draws the statusline beneath its own default line.
///
/// # Errors
///
/// Returns an error string when `<home>/.gemini/antigravity-cli/settings.json` exists
/// but is invalid JSON.
pub fn antigravity_stacks_with_default(ports: &dyn Ports, home_dir: &str) -> Result<bool, String> {
    let path = join_path(
        &join_path(&join_path(home_dir, ".gemini"), "antigravity-cli"),
        "settings.json",
    );
    let Some(raw) = ports.read_text(&path) else {
        return Ok(false);
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    Ok(parsed
        .get("statusLine")
        .and_then(|s| s.get("stack_with_default"))
        .and_then(Value::as_bool)
        == Some(true))
}

/// Resolved layer settings or non-fatal cascade warning produced by [`statusline_settings_for_render`].
#[derive(Clone, Debug, PartialEq)]
pub struct StatuslineRenderSettings {
    pub settings: Option<Value>,
    pub problem: Option<String>,
}

/// Resolves live statusline settings from `AGENT_SHIM_STATUSLINE` (strict) or the cascade files (tolerant: a cascade that cannot be used gives no settings and says why).
///
/// # Errors
///
/// Returns the refusal when `AGENT_SHIM_STATUSLINE` is set to text that is not JSON, or to settings that are not a layer or cannot be drawn.
pub fn statusline_settings_for_render(
    ports: &dyn Ports,
    paths: &LayoutPaths,
    env: &BTreeMap<String, String>,
    cwd: &str,
    home: &str,
    is_time_zone: &dyn Fn(&str) -> bool,
) -> Result<StatuslineRenderSettings, String> {
    if let Some(raw) = env.get(STATUSLINE_VARIABLE).filter(|v| !v.is_empty()) {
        return Ok(StatuslineRenderSettings {
            settings: Some(settings_from_variable(raw)?),
            problem: None,
        });
    }
    let found =
        statusline_settings_from_cascade_tolerant(ports, paths, env, cwd, home, is_time_zone)
            .and_then(|settings| {
                resolve_statusline(settings.as_ref())
                    .map(|_| settings)
                    .map_err(|error| format!("launch.statusline: {}.", error.message()))
            });
    Ok(match found {
        Ok(settings) => StatuslineRenderSettings {
            settings,
            problem: None,
        },
        Err(problem) => StatuslineRenderSettings {
            settings: None,
            problem: Some(problem),
        },
    })
}

/// The layer `raw`, the value of `AGENT_SHIM_STATUSLINE`, holds, or why it cannot be used.
fn settings_from_variable(raw: &str) -> Result<Value, String> {
    let refused = |reason: String| format!("{STATUSLINE_VARIABLE}: {reason}.");
    let parsed: Value =
        serde_json::from_str(raw).map_err(|_| refused("not valid JSON".to_owned()))?;
    let checked = check_layer_issues(&parsed).map_err(|issues| {
        refused(
            issues
                .iter()
                .map(|(keys, reason)| {
                    let place = if keys.is_empty() {
                        "(root)".to_owned()
                    } else {
                        keys.join(".")
                    };
                    format!("{place}: {reason}")
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
    })?;
    resolve_statusline(Some(&checked)).map_err(|error| refused(error.message()))?;
    Ok(checked)
}

/// What the command did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NativeStatuslineOutcome {
    Print {
        output: String,
        warning: Option<String>,
    },
    RunExternalRenderer {
        command: String,
        stdin_json: String,
    },
}

fn read_identity_name_and_label_tolerant(
    ports: &dyn Ports,
    identities_dir: &str,
    id: &str,
    is_time_zone: &dyn Fn(&str) -> bool,
) -> (Option<String>, Option<String>) {
    if !is_identity_directory_id(id) || !is_stored_name(id) {
        return (None, None);
    }
    let Some(raw) = ports.read_text(&join_path(&join_path(identities_dir, id), "identity.json"))
    else {
        return (None, None);
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return (None, None);
    };
    let Ok((validated, _)) =
        strip_unknown_keys_and_parse(&parsed, &|v| parse_identity(v, is_time_zone))
    else {
        return (None, None);
    };
    let name = validated
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let label = validated
        .get("label")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (name, label)
}

/// Runs the command over the payload the client wrote to standard input, covering providers, door cost, Antigravity stacking,
/// non-fatal cascade fallback warnings, and external renderer hand-off.
///
/// # Errors
///
/// Returns an error string when strict `AGENT_SHIM_STATUSLINE` or resolved settings fail validation.
#[allow(clippy::too_many_arguments)]
pub fn run_statusline_native(
    stdin: &str,
    env: &BTreeMap<String, String>,
    machine: &Machine<'_>,
    paths: &LayoutPaths,
    now_ms: f64,
    cwd: &str,
    home: &str,
) -> Result<NativeStatuslineOutcome, String> {
    let payload: Value = serde_json::from_str(stdin).unwrap_or(Value::Null);
    let ports = machine.ports;
    let identity = identity_of(env);
    let mut identity_name = None;
    let mut identity_label = None;
    let mut snapshot = None;
    let account;
    if let Some(id) = &identity {
        (identity_name, identity_label) = read_identity_name_and_label_tolerant(
            ports,
            &paths.identities_dir,
            id,
            machine.is_time_zone,
        );
        snapshot = read_usage_snapshot(ports, &paths.usage_snapshots_dir, id);
        account = read_account_metadata(ports, &paths.identities_dir, id);
    } else {
        let file = match env.get("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
            Some(dir) => join_path(dir, ".claude.json"),
            None => join_path(home, ".claude.json"),
        };
        account = read_account_metadata_file(ports, &file);
    }

    let provider_name = env
        .get("AGENT_SHIM_PROVIDER")
        .filter(|name| !name.is_empty())
        .and_then(|display_name| (machine.provider_name_of)(display_name));

    let supervised = headroom_socket_target(ports, machine.socket_trust, paths);
    let target = headroom_target_of(env, supervised.as_deref());
    let session_id = headroom_session_id_of(&payload, env);
    let headroom = match (&target, &session_id) {
        (Some(target), Some(session)) => {
            fetch_headroom_session_stats(machine.headroom, target, session)
                .map(|stats| stats.to_json())
        }
        _ => None,
    };

    let mut routed_target: Option<String> = None;
    let mut model_choice: Option<Value> = None;
    if let Some(session) = session_header_of(env)
        && let Some(last) = last_main_loop_record(
            ports,
            &paths.usage_log_dir,
            now_ms - ROUTED_TARGET_LOOKBACK_MS,
            &session,
        )
        && let (Some(model), Some(provider)) = (last["model"].as_str(), last["provider"].as_str())
    {
        if Some(provider) != provider_name.as_deref() {
            routed_target = Some(format!("{provider}/{model}"));
        }
        if let Some(requested) = last["requestedModel"]
            .as_str()
            .filter(|requested| *requested != model)
        {
            model_choice = Some(serde_json::json!({
                "requested": requested,
                "served": model,
                "provider": provider,
                "providers": last.get("candidateProviders").cloned().unwrap_or_else(|| serde_json::json!([])),
            }));
        }
    }

    if let Some(command) = env
        .get("AGENT_SHIM_STATUSLINE_CMD")
        .filter(|cmd| !cmd.is_empty())
    {
        let params = EnrichParams {
            payload: &payload,
            env,
            snapshot: snapshot.as_ref(),
            identity_name: identity_name.as_deref(),
            identity_label: identity_label.as_deref(),
            account: account.as_ref(),
            provider_name: provider_name.as_deref(),
            now_ms,
            headroom: headroom.as_ref(),
            routed_target: routed_target.as_deref(),
            model_choice: model_choice.as_ref(),
            door_cost_usd: None,
        };
        let (enriched, _) = enrich_statusline_payload(&params);
        let stdin_json = format!(
            "{}\n",
            serde_json::to_string(&enriched).map_err(|e| e.to_string())?
        );
        return Ok(NativeStatuslineOutcome::RunExternalRenderer {
            command: command.clone(),
            stdin_json,
        });
    }

    let live = statusline_settings_for_render(ports, paths, env, cwd, home, machine.is_time_zone)?;
    let warning = live
        .problem
        .map(|p| format!("agent-shim: statusline: {p}. Drawing with the defaults."));
    let settings = resolve_statusline(live.settings.as_ref()).map_err(|e| e.message())?;
    let header_names: Vec<&str> = settings["layout"]["header"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let row_names: Vec<&str> = settings["layout"]["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let client_payload = parse_client_payload(&payload);
    let conv_id = client_payload.get("session_id").and_then(Value::as_str);
    let cost_total_duration_ms = client_payload
        .get("cost")
        .and_then(|c| c.get("total_duration_ms"))
        .and_then(Value::as_f64);
    let door_cost_usd = if header_names
        .iter()
        .any(|name| matches!(*name, "cost" | "dailyCost"))
        && let Some(conv_id) = conv_id
        && let Some(models) =
            read_global_models_over_ports(ports, &paths.global_config_file, machine.is_time_zone)
    {
        let prices = prices_from_models_config(&models);
        if prices.is_empty() {
            None
        } else {
            read_door_cost_usd_from_ports(
                ports,
                &paths.usage_log_dir,
                &prices,
                conv_id,
                now_ms,
                cost_total_duration_ms,
            )
        }
    } else {
        None
    };

    let params = EnrichParams {
        payload: &payload,
        env,
        snapshot: snapshot.as_ref(),
        identity_name: identity_name.as_deref(),
        identity_label: identity_label.as_deref(),
        account: account.as_ref(),
        provider_name: provider_name.as_deref(),
        now_ms,
        headroom: headroom.as_ref(),
        routed_target: routed_target.as_deref(),
        model_choice: model_choice.as_ref(),
        door_cost_usd,
    };
    let (_, summary) = enrich_statusline_payload(&params);
    let stacked_under_default = if is_antigravity_payload(&payload) {
        antigravity_stacks_with_default(ports, home).unwrap_or(false)
    } else {
        false
    };
    let max_width = settings["layout"]["maxWidth"]
        .as_u64()
        .and_then(|width| usize::try_from(width).ok())
        .unwrap_or(0);
    let widths = widths_of(
        &payload,
        env,
        max_width,
        settings["layout"]["forceMaxWidth"].as_bool() == Some(true),
    );
    let memory_use = if row_names.contains(&"memory") {
        (machine.memory_use)()
    } else {
        None
    };
    let input = RenderInput {
        summary: &summary,
        payload: &client_payload,
        terminal_width: widths.terminal,
        line_width: Some(widths.line),
        now_ms,
        settings: &settings,
        ports,
        env,
        wall_clock: machine.wall_clock,
        memory_use,
        stacked_under_default,
    };
    Ok(NativeStatuslineOutcome::Print {
        output: render_statusline_block(&input),
        warning,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::json;

    use crate::headroom::{HeadroomGet, SocketPathStat, SocketTrust};
    use crate::paths::LayoutPaths;
    use crate::ports::{EntryKind, FileRange};

    use super::*;

    struct TestPorts(RefCell<BTreeMap<String, String>>);

    impl Ports for TestPorts {
        fn run(&self, _: &str, _: &[&str], _: &str) -> Option<String> {
            None
        }
        fn run_in_file(&self, _: &str, _: &[&str], _: &str) -> Option<String> {
            None
        }
        fn home_directory(&self) -> String {
            "/home/u".to_owned()
        }
        fn entry_kind(&self, path: &str) -> Option<EntryKind> {
            self.0
                .borrow()
                .contains_key(path)
                .then_some(EntryKind::File)
        }
        fn real_path(&self, path: &str) -> Option<String> {
            Some(path.to_owned())
        }
        fn read_range(&self, _: &str, _: u64, _: u64) -> Option<FileRange> {
            None
        }
        fn read_text(&self, path: &str) -> Option<String> {
            self.0.borrow().get(path).cloned()
        }
        fn file_size(&self, _: &str) -> Option<u64> {
            None
        }
        fn list_directory(&self, dir: &str) -> Option<Vec<String>> {
            let prefix = format!("{}/", dir.trim_end_matches('/'));
            let names: Vec<String> = self
                .0
                .borrow()
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|rel| !rel.contains('/'))
                .map(str::to_owned)
                .collect();
            (!names.is_empty()).then_some(names)
        }
        fn write_text(&self, path: &str, text: &str) {
            self.0.borrow_mut().insert(path.to_owned(), text.to_owned());
        }
        fn remove_path(&self, path: &str) {
            self.0.borrow_mut().remove(path);
        }
        fn state_directory(&self) -> String {
            "/state".to_owned()
        }
        fn absolute_path(&self, path: &str) -> String {
            path.to_owned()
        }
        fn local_day(&self, _: f64) -> String {
            "2026-12-16".to_owned()
        }
        fn modified_at_ms(&self, _: &str) -> Option<f64> {
            None
        }
    }

    struct NoHeadroom;
    impl HeadroomGet for NoHeadroom {
        fn get(
            &self,
            _: &crate::headroom::HeadroomTarget,
            _: &str,
            _: u64,
        ) -> Option<(u16, String)> {
            None
        }
    }
    struct DummyTrust;
    impl SocketTrust for DummyTrust {
        fn has_unix_sockets(&self) -> bool {
            true
        }
        fn current_uid(&self) -> u32 {
            1000
        }
        fn lstat(&self, _: &str) -> Option<SocketPathStat> {
            None
        }
    }

    #[test]
    fn native_statusline_handles_providers_antigravity_renderer_and_broken_config() {
        let paths = LayoutPaths::build("/home/u/.agent-shim");
        let mut files = BTreeMap::new();
        files.insert(
            format!("{}/zai.json", paths.providers_dir),
            json!({
                "kind": "http",
                "displayName": "Z.AI",
                "baseUrl": "https://api.z.ai/api/anthropic",
                "credential": { "sources": [{ "env": "ZAI_API_KEY" }] }
            })
            .to_string(),
        );
        files.insert(
            "/home/u/.gemini/antigravity-cli/settings.json".to_owned(),
            json!({ "statusLine": { "stack_with_default": true } }).to_string(),
        );
        files.insert(
            paths.global_config_file.clone(),
            "{ not valid json".to_owned(),
        );
        let ports = TestPorts(RefCell::new(files));
        let headroom = NoHeadroom;
        let trust = DummyTrust;
        let wall_clock = |_: f64, _: f64, _: bool, _: &str| "12:00".to_owned();
        let mem = || None;
        let tz = |_: &str| true;
        let machine = Machine {
            ports: &ports,
            headroom: &headroom,
            socket_trust: &trust,
            wall_clock: &wall_clock,
            memory_use: &mem,
            is_time_zone: &tz,
            provider_name_of: &|shown| (shown == "Z.AI").then(|| "zai".to_owned()),
        };

        assert!(antigravity_stacks_with_default(&ports, "/home/u").unwrap());

        let mut env = BTreeMap::new();
        env.insert("AGENT_SHIM_PROVIDER".to_owned(), "Z.AI".to_owned());

        // Native statusline resolves Z.AI and warns non-fatally on broken config.json.
        let native = run_statusline_native(
            r#"{"product":"antigravity","model":{"display_name":"Gemini"}}"#,
            &env,
            &machine,
            &paths,
            1_700_000_000_000.0,
            "/home/u",
            "/home/u",
        )
        .expect("native fallback");
        match native {
            NativeStatuslineOutcome::Print { warning, .. } => {
                assert!(
                    warning
                        .as_deref()
                        .unwrap_or("")
                        .contains("Drawing with the defaults.")
                );
            }
            NativeStatuslineOutcome::RunExternalRenderer { .. } => panic!("unexpected renderer"),
        }

        // External renderer returns RunExternalRenderer with agent_shim payload.
        env.insert("AGENT_SHIM_STATUSLINE_CMD".to_owned(), "cat".to_owned());
        let ext = run_statusline_native(
            "{}",
            &env,
            &machine,
            &paths,
            1_700_000_000_000.0,
            "/home/u",
            "/home/u",
        )
        .expect("external renderer");
        match ext {
            NativeStatuslineOutcome::RunExternalRenderer {
                command,
                stdin_json,
            } => {
                assert_eq!(command, "cat");
                let parsed: Value = serde_json::from_str(&stdin_json).unwrap();
                assert_eq!(parsed["agent_shim"]["provider"], json!("Z.AI"));
            }
            NativeStatuslineOutcome::Print { .. } => panic!("expected RunExternalRenderer"),
        }
    }
}
