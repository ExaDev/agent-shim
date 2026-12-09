//! The `statusline` command: reads the client's payload, adds what the door knows, and draws the line, deciding for itself which of the cases the TypeScript handles it can answer exactly.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::cascade_loader::statusline_settings_from_cascade;
use crate::enrich::{EnrichParams, enrich_statusline_payload, identity_of};
use crate::headroom::{
    HeadroomGet, SocketTrust, fetch_headroom_session_stats, headroom_session_id_of,
    headroom_socket_target, headroom_target_of,
};
use crate::identity_store::{IdentityRead, read_identity_name_and_label};
use crate::path_join::join_path;
use crate::paths::LayoutPaths;
use crate::payload::parse_client_payload;
use crate::ports::Ports;
use crate::render::{RenderInput, render_statusline_block, widths_of};
use crate::statusline_settings::{check_layer, resolve_statusline};
use crate::usage_store::{
    last_main_loop_record, read_account_metadata, read_account_metadata_file, read_usage_snapshot,
};

/// How far back the statusline looks for the session's last served target: long enough that an idle session still shows its last routing, short enough that the records read stay few.
const ROUTED_TARGET_LOOKBACK_MS: f64 = 3_600_000.0;

/// What the command did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The line to print, without its final newline.
    Print(String),
    /// This case is one the command does not answer itself: the TypeScript implementation must.
    Delegate(&'static str),
}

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

/// Whether the Antigravity CLI draws the statusline command's output below its own built-in line (`statusLine.stack_with_default`) rather than in place of it. False when the settings file is absent, unreadable, not valid JSON, or the setting is not `true`.
fn antigravity_stacks_with_default(ports: &dyn Ports, home: &str) -> bool {
    let path = join_path(
        &join_path(&join_path(home, ".gemini"), "antigravity-cli"),
        "settings.json",
    );
    let Some(raw) = ports.read_text(&path) else {
        return false;
    };
    let Ok(settings) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    settings
        .get("statusLine")
        .and_then(|status_line| status_line.get("stack_with_default"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Runs the command over the payload the client wrote to standard input.
pub fn run_statusline(
    stdin: &str,
    env: &BTreeMap<String, String>,
    machine: &Machine<'_>,
    paths: &LayoutPaths,
    now_ms: f64,
    cwd: &str,
    home: &str,
) -> Outcome {
    let payload: Value = serde_json::from_str(stdin).unwrap_or(Value::Null);
    let non_empty = |name: &str| env.get(name).is_some_and(|value| !value.is_empty());
    if non_empty("AGENT_SHIM_STATUSLINE_CMD") {
        return Outcome::Delegate("a renderer is named in AGENT_SHIM_STATUSLINE_CMD");
    }
    if non_empty("AGENT_SHIM_PROVIDER") {
        return Outcome::Delegate(
            "a provider is selected, whose registered name is read from the provider files",
        );
    }
    if env
        .get("HEADROOM_PROXY_URL")
        .is_some_and(|url| !url.trim_matches(crate::sanitise::is_js_space).is_empty())
    {
        return Outcome::Delegate("headroom is reached over the network");
    }
    let ports = machine.ports;
    let settings = if let Some(raw) = env
        .get("AGENT_SHIM_STATUSLINE")
        .filter(|raw| !raw.is_empty())
    {
        let Some(parsed) = serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| check_layer(&value).ok())
        else {
            return Outcome::Delegate("AGENT_SHIM_STATUSLINE does not hold valid settings");
        };
        match resolve_statusline(Some(&parsed)) {
            Ok(resolved) => resolved,
            Err(_) => {
                return Outcome::Delegate(
                    "AGENT_SHIM_STATUSLINE holds settings that cannot be drawn",
                );
            }
        }
    } else {
        let from_files = match statusline_settings_from_cascade(
            ports,
            paths,
            env,
            cwd,
            home,
            machine.is_time_zone,
        ) {
            Ok(settings) => settings,
            Err(_) => {
                return Outcome::Delegate(
                    "the configuration files are read through the TypeScript, which reports what is wrong with them",
                );
            }
        };
        match resolve_statusline(from_files.as_ref()) {
            Ok(resolved) => resolved,
            Err(_) => return Outcome::Delegate("the configured settings cannot be drawn"),
        }
    };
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
    if header_names
        .iter()
        .any(|name| matches!(*name, "cost" | "dailyCost"))
    {
        return Outcome::Delegate("a cost is drawn, which is priced from the models file");
    }
    let identity = identity_of(env);
    let mut identity_name = None;
    let mut identity_label = None;
    let mut snapshot = None;
    let account;
    if let Some(id) = &identity {
        match read_identity_name_and_label(ports, &paths.identities_dir, id, machine.is_time_zone) {
            IdentityRead::Found { name, label } => {
                identity_name = Some(name);
                identity_label = label;
            }
            IdentityRead::Absent => {}
            IdentityRead::Unchecked => {
                return Outcome::Delegate(
                    "the identity file holds settings this build does not check",
                );
            }
        }
        snapshot = read_usage_snapshot(ports, &paths.usage_snapshots_dir, id);
        account = read_account_metadata(ports, &paths.identities_dir, id);
    } else {
        // A session outside agent-shim keeps its profile where Claude Code does: in the pinned configuration directory, else the home directory.
        let file = match env.get("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
            Some(dir) => join_path(dir, ".claude.json"),
            None => join_path(home, ".claude.json"),
        };
        account = read_account_metadata_file(ports, &file);
    }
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
        routed_target = Some(format!("{provider}/{model}"));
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
    let params = EnrichParams {
        payload: &payload,
        env,
        snapshot: snapshot.as_ref(),
        identity_name: identity_name.as_deref(),
        identity_label: identity_label.as_deref(),
        account: account.as_ref(),
        provider_name: None,
        now_ms,
        headroom: headroom.as_ref(),
        routed_target: routed_target.as_deref(),
        model_choice: model_choice.as_ref(),
        door_cost_usd: None,
    };
    let (_, summary) = enrich_statusline_payload(&params);
    let client_payload = parse_client_payload(&payload);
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
    let stacked_under_default = payload.get("product").and_then(Value::as_str)
        == Some("antigravity")
        && antigravity_stacks_with_default(ports, home);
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
    Outcome::Print(render_statusline_block(&input))
}
