//! The built-in statusline, laid out and coloured: the header segments the settings list, then the rows, in the lines the width allows.

use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::Value;

use crate::elements::{
    Context, account_segment, added_dirs_row, advisor_segment, agents_row, compaction_wanted,
    compactions_row, context_row, cost_segment, custom_line, daily_cost_segment, duration_segment,
    effort_segment, environment_row, extra_segment, git_files_row, headroom_segment,
    identity_segment, mcp_row, memory_row, model_segment, output_style_segment, project_segment,
    prompt_cache_row, provider_segment, quota_row, route_segment, session_name_segment,
    session_time_row, skills_row, speed_segment, todos_row, tokens_row, tools_row, vcs_segment,
    version_segment,
};
use crate::layout::{
    DrawnRow, HeaderPart, RowOutput, RowsLayoutSettings, SEPARATOR, compact_units, header_units,
    layout_header, layout_rows, pack_lines,
};
use crate::payload::view_of;
use crate::ports::Ports;
use crate::reader::read_transcript;
use crate::transcript_identity::read_transcript_identity;
use crate::width::string_width;

/// Claude Code indents the status line one column from the terminal edge and truncates at its own usable width, replacing the final column with an ellipsis. The usable width is short of the terminal's by this many columns.
pub const RESERVED_COLUMNS: usize = 4;
/// The narrowest a line is drawn in.
pub const MIN_STATUSLINE_COLUMNS: usize = 20;
/// The character a rule between the header and the rows is drawn with.
const RULE_CHARACTER: &str = "\u{2500}";

/// The columns a line may use on a terminal of `terminal_columns`: what the client leaves after its own reserve, and never fewer than a line can be drawn in.
pub fn line_width_of(terminal_columns: usize) -> usize {
    MIN_STATUSLINE_COLUMNS.max(terminal_columns.saturating_sub(RESERVED_COLUMNS))
}

/// What one render takes.
pub struct RenderInput<'a> {
    /// What the door knows about the session.
    pub summary: &'a Value,
    /// The client's payload, read into the fields the statusline uses.
    pub payload: &'a Value,
    pub terminal_width: usize,
    /// The columns a line may use; the terminal's width less the client's reserve when omitted.
    pub line_width: Option<usize>,
    pub now_ms: f64,
    /// The settings, resolved.
    pub settings: &'a Value,
    pub ports: &'a dyn Ports,
    pub env: &'a BTreeMap<String, String>,
    /// Writes an instant as a wall-clock time in the machine's locale and zone.
    pub wall_clock: &'a dyn Fn(f64, f64, bool, &str) -> String,
    pub memory_use: Option<(f64, f64)>,
    /// Whether the client draws its own line with the model's name above this one, so the name would repeat it.
    pub stacked_under_default: bool,
}

type HeaderSegment = fn(&Context<'_>) -> Option<String>;
type RowElement = fn(&Context<'_>) -> RowOutput;

/// The colour role a header segment is painted in, and how it draws, by the name the settings give it.
fn header_element(name: &str) -> Option<(&'static str, Option<HeaderSegment>)> {
    let simple = |role: &'static str, segment: HeaderSegment| Some((role, Some(segment)));
    match name {
        "model" => Some(("model", None)),
        "provider" => simple("model", provider_segment),
        "route" => simple("label", route_segment),
        "account" => simple("label", account_segment),
        "identity" => simple("label", identity_segment),
        "headroom" => simple("label", headroom_segment),
        "project" => simple("project", project_segment),
        "vcs" => simple("git", vcs_segment),
        "effort" => simple("model", effort_segment),
        "advisor" => simple("label", advisor_segment),
        "version" => simple("label", version_segment),
        "outputStyle" => simple("label", output_style_segment),
        "cost" => simple("label", cost_segment),
        "dailyCost" => simple("label", daily_cost_segment),
        "sessionName" => simple("label", session_name_segment),
        "duration" => simple("label", duration_segment),
        "speed" => simple("label", speed_segment),
        "extra" => simple("label", extra_segment),
        _ => None,
    }
}

fn row_element(name: &str) -> Option<RowElement> {
    Some(match name {
        "context" => context_row,
        "quota" => quota_row,
        "addedDirs" => added_dirs_row,
        "gitFiles" => git_files_row,
        "memory" => memory_row,
        "environment" => environment_row,
        "sessionTime" => session_time_row,
        "promptCache" => prompt_cache_row,
        "compactions" => compactions_row,
        "tokens" => tokens_row,
        "todos" => todos_row,
        "skills" => skills_row,
        "mcp" => mcp_row,
        "tools" => tools_row,
        "agents" => agents_row,
        _ => return None,
    })
}

fn names<'a>(settings: &'a Value, list: &str) -> Vec<&'a str> {
    settings["layout"][list]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The rows' own settings for laying them out.
fn rows_layout_settings(settings: &Value) -> RowsLayoutSettings {
    let strings = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect()
    };
    RowsLayoutSettings {
        merge_bars: settings["layout"]["mergeBars"].as_bool().unwrap_or(false),
        merge: settings["layout"]["merge"]
            .as_array()
            .into_iter()
            .flatten()
            .map(strings)
            .collect(),
        right_align: strings(&settings["layout"]["rightAlign"]),
        bar_cells: settings["bar"]["width"]
            .as_u64()
            .and_then(|width| usize::try_from(width).ok())
            .unwrap_or(10),
    }
}

/// The built-in statusline, laid out and coloured: the header segments the settings list (each in the colour of its role), the rows beneath them, and the person's own line above or below.
pub fn render_statusline_block(input: &RenderInput<'_>) -> String {
    let settings = input.settings;
    let width = input
        .line_width
        .unwrap_or_else(|| line_width_of(input.terminal_width));
    let header_names = names(settings, "header");
    let row_names = names(settings, "rows");
    let transcript_path = input.payload["transcript_path"].as_str();
    let uses = |wanted: &[&str]| {
        header_names
            .iter()
            .chain(row_names.iter())
            .any(|name| wanted.contains(name))
    };
    let identity = if uses(&["model", "advisor"]) {
        transcript_path.map(|path| read_transcript_identity(input.ports, path))
    } else {
        None
    };
    let mut context = Context {
        summary: input.summary,
        payload: input.payload,
        settings,
        colour_enabled: !input.env.contains_key("NO_COLOR"),
        env: input.env,
        served_model: identity.as_ref().and_then(|found| found.model.as_deref()),
        advisor_model: identity.as_ref().and_then(|found| found.advisor.as_deref()),
        now_ms: input.now_ms,
        wall_clock: input.wall_clock,
        width,
        terminal_width: input.terminal_width,
        ports: input.ports,
        vcs: RefCell::default(),
        frame: RefCell::default(),
        transcript: None,
        memory_use: input.memory_use,
    };
    let needs_transcript = uses(&[
        "sessionName",
        "sessionTime",
        "promptCache",
        "compactions",
        "tokens",
        "todos",
        "skills",
        "mcp",
        "tools",
        "agents",
    ]) || compaction_wanted(&context);
    let facts = if needs_transcript {
        transcript_path
            .filter(|path| !path.is_empty())
            .and_then(|path| read_transcript(input.ports, input.env, path, input.now_ms))
            .map(|facts| facts.to_context_json())
    } else {
        None
    };
    context.transcript = facts.as_ref();
    let view = view_of(input.payload);
    let client_name = if input.stacked_under_default {
        None
    } else {
        view["clientModelName"].as_str()
    };
    // The segments drawn are the ones the settings list, in the order they list them.
    let parts: Vec<HeaderPart> = header_names
        .iter()
        .filter_map(|name| {
            let (role, segment) = header_element(name)?;
            let text = match segment {
                Some(segment) => segment(&context)?,
                None => model_segment(&context, client_name)?,
            };
            Some(HeaderPart {
                name: (*name).to_owned(),
                text: context_paint(&context, role, &text),
            })
        })
        .collect();
    let units = header_units(
        &parts,
        settings["git"]["branchOverflow"].as_str() == Some("truncate"),
    );
    let drawn: Vec<DrawnRow> = row_names
        .iter()
        .filter_map(|name| {
            Some(DrawnRow {
                name: (*name).to_owned(),
                output: row_element(name)?(&context),
            })
        })
        .collect();
    let bar_cells = settings["bar"]["width"]
        .as_u64()
        .and_then(|cells| usize::try_from(cells).ok())
        .unwrap_or(10);
    let body: Vec<String> = if settings["layout"]["mode"].as_str() == Some("compact") {
        let mut all = units;
        all.extend(compact_units(&drawn, bar_cells));
        pack_lines(&all, width, SEPARATOR)
            .iter()
            .map(|line| line.join(SEPARATOR))
            .collect()
    } else {
        let header_lines: Vec<String> = if units.is_empty() {
            Vec::new()
        } else {
            layout_header(&units, width, SEPARATOR)
                .split('\n')
                .map(str::to_owned)
                .collect()
        };
        let row_lines = layout_rows(&drawn, &rows_layout_settings(settings), width);
        let rule = if settings["layout"]["rule"].as_str() == Some("belowHeader")
            && !header_lines.is_empty()
            && !row_lines.is_empty()
        {
            let widest = header_lines
                .iter()
                .map(|line| string_width(line))
                .max()
                .unwrap_or(0)
                .max(MIN_STATUSLINE_COLUMNS);
            vec![context_paint(
                &context,
                "label",
                &RULE_CHARACTER.repeat(width.min(widest)),
            )]
        } else {
            Vec::new()
        };
        header_lines
            .into_iter()
            .chain(rule)
            .chain(row_lines)
            .collect()
    };
    // The frame is worked out in every render, whatever the layout draws, as claude-hud applies its context cache on every refresh, so a frame is kept, or a restored one written back, even while neither the context row nor the speed segment is listed.
    crate::elements::drawn_context_frame(&context);
    // The person's own line sits above everything or below it, not among the rows.
    match custom_line(&context) {
        None => body.join("\n"),
        Some(custom) if settings["customLine"]["position"].as_str() == Some("first") => {
            std::iter::once(custom)
                .chain(body)
                .collect::<Vec<_>>()
                .join("\n")
        }
        Some(custom) => body
            .into_iter()
            .chain(std::iter::once(custom))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn context_paint(context: &Context<'_>, role: &str, text: &str) -> String {
    crate::elements::paint_role(context, role, text)
}

/// The width assumed when neither the payload nor the environment names one.
pub const DEFAULT_COLUMNS: usize = 80;

/// How wide the terminal is taken to be and how many columns a line is drawn to.
#[derive(Debug, PartialEq, Eq)]
pub struct Widths {
    pub terminal: usize,
    pub line: usize,
}

/// The widths a statusline renders for. A forced `max_width` is both, whatever the client reports. Otherwise the payload's own `terminal_width`, then the environment's `COLUMNS`, then a configured `max_width` of at least the narrowest line, then the default.
pub fn widths_of(
    payload: &Value,
    env: &BTreeMap<String, String>,
    max_width: usize,
    force_max_width: bool,
) -> Widths {
    let configured = Widths {
        terminal: max_width,
        line: max_width,
    };
    if force_max_width {
        return configured;
    }
    let reported = |terminal: usize| Widths {
        terminal,
        line: line_width_of(terminal),
    };
    if let Some(width) = payload
        .get("terminal_width")
        .and_then(Value::as_f64)
        .filter(|width| width.is_finite() && *width > 0.0)
    {
        return reported(width.floor() as usize);
    }
    if let Some(columns) = env
        .get("COLUMNS")
        .and_then(|text| parse_int_prefix(text))
        .filter(|columns| *columns > 0)
    {
        return reported(columns);
    }
    if max_width >= MIN_STATUSLINE_COLUMNS {
        configured
    } else {
        reported(DEFAULT_COLUMNS)
    }
}

/// The leading integer of a text as `Number.parseInt(text, 10)` reads it: optional leading whitespace and sign, then digits, ignoring what follows.
fn parse_int_prefix(text: &str) -> Option<usize> {
    let trimmed = text.trim_start_matches(crate::sanitise::is_js_space);
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    digits[..end].parse().ok()
}
