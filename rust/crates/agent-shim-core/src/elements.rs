//! The statusline's header segments: each draws one fact about the session as text, or nothing.

use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::Value;

use crate::bar_grid::BarCell;
use crate::colour::ColourSetting;
use crate::config_counts::count_configuration;
use crate::context_frame::context_frame_of;
use crate::cost::format_usd;
use crate::daily_ledger::{CostSource, DailyCost, record_daily_spend};
use crate::graphemes::{graphemes_of, leading_graphemes};
use crate::iso_time::parse_iso_ms;
use crate::layout::{RowOutput, SEPARATOR, pack_lines};
use crate::memory::format_bytes;
use crate::messages::translate;
use crate::messages::{paint_core, write_around};
use crate::model_id::parse_claude_model_id;
use crate::numbers::{to_fixed, written_percent};
use crate::palette::Palette;
use crate::path_join::join_path;
use crate::payload::{context_view_of, view_of};
use crate::platform::{
    ModelPlatform, hides_subscription_windows, is_bedrock_model_id, model_platform_of,
};
use crate::ports::Ports;
use crate::project_path::{PathLevels, added_dir_names, format_project_path};
use crate::sanitise::{
    bounded_display_text, bounded_visible_words, could_show_something, is_js_space,
    visible_display_text,
};
use crate::session_format::{format_ago, format_elapsed, format_span};
use crate::style::{
    Bands, BarStyle, Gradient, OkRole, draw_bar, format_duration, format_tokens, status_color,
    with_color,
};
use crate::truncate::{truncate_to_columns, truncate_with_ellipsis};
use crate::vcs::{
    ChangeKind, GitQuery, VcsKind, VcsStatus, is_jj_repository, read_git_status, read_jj_status,
};
use crate::width::string_width;

/// Everything a segment needs to draw itself.
pub struct Context<'a> {
    /// What the front door knows about the session.
    pub summary: &'a Value,
    /// The client's payload, read into the fields the statusline uses.
    pub payload: &'a Value,
    /// The settings, resolved.
    pub settings: &'a Value,
    pub colour_enabled: bool,
    /// The environment the statusline runs in.
    pub env: &'a BTreeMap<String, String>,
    /// The model and advisor of the newest assistant record in the session's transcript.
    pub served_model: Option<&'a str>,
    pub advisor_model: Option<&'a str>,
    /// The time the statusline is drawn at, in milliseconds since the epoch.
    pub now_ms: f64,
    /// The columns a row may use, and the columns the terminal has.
    pub width: usize,
    pub terminal_width: usize,
    /// What the statusline reads from the machine.
    pub ports: &'a dyn Ports,
    /// The version control status read for this render, kept so the elements that need it cost one read between them.
    pub vcs: RefCell<Option<Option<VcsStatus>>>,
    /// The context window frame drawn for this render, kept so the elements that need it share one reading of the transcript's cache.
    pub frame: RefCell<Option<Option<Value>>>,
    /// Writes an instant as a wall-clock time in the machine's locale and zone (`at_ms`, `now_ms`, seconds, hour cycle). The locale and the zone are checked where the closure is made, so it cannot fail for the instants a statusline holds.
    pub wall_clock: &'a dyn Fn(f64, f64, bool, &str) -> String,
    /// What the session's transcript says, or `None` when the client names none or it cannot be read.
    pub transcript: Option<&'a Value>,
    /// The machine's memory in use and in total, in bytes.
    pub memory_use: Option<(f64, f64)>,
}

impl Context<'_> {
    fn language(&self) -> &str {
        self.settings["language"].as_str().unwrap_or("en")
    }

    /// The message `id` in the settings' language with `values`.
    fn t(&self, id: &str, values: &[(&str, String)]) -> String {
        let map: BTreeMap<String, String> = values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        translate(self.language(), id, &map).unwrap_or_default()
    }

    fn summary_text(&self, key: &str) -> Option<&str> {
        self.summary.get(key).and_then(Value::as_str)
    }

    /// Text `text` in the colour of `role`, as the palette paints it.
    fn paint(&self, role: &str, text: &str) -> String {
        let colours = self.settings["colours"].clone();
        let lookup = move |name: &str| {
            let value = colours.get(name)?;
            match value {
                Value::Number(number) => number
                    .as_u64()
                    .and_then(|index| u32::try_from(index).ok())
                    .map(ColourSetting::Index),
                Value::String(text) => Some(ColourSetting::Text(text.clone())),
                _ => None,
            }
        };
        Palette {
            colours: &lookup,
            enabled: self.colour_enabled,
        }
        .paint(role, text)
    }
}

/// The Claude Code release the session runs, as the client reports it (cleaned like any text from outside the statusline), or `None` when it reports none.
pub fn version_segment(context: &Context<'_>) -> Option<String> {
    let version = bounded_display_text(
        context
            .payload
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    (!version.is_empty()).then(|| context.t("version.label", &[("version", version)]))
}

const EFFORT_SYMBOLS: [(&str, &str); 5] = [
    ("low", "\u{25CB}"),
    ("medium", "\u{25D4}"),
    ("high", "\u{25D1}"),
    ("xhigh", "\u{25D5}"),
    ("max", "\u{25CF}"),
];

/// The session's reasoning effort, or `None` when the client reports none.
pub fn effort_segment(context: &Context<'_>) -> Option<String> {
    let effort = context.payload.get("effort");
    let raw = effort
        .and_then(Value::as_str)
        .or_else(|| {
            effort
                .and_then(|value| value.get("level"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let level = bounded_display_text(raw).to_lowercase();
    if level.is_empty() {
        return None;
    }
    let name = if EFFORT_SYMBOLS.iter().any(|(known, _)| *known == level) {
        context.t(&format!("effort.{level}"), &[])
    } else {
        level.clone()
    };
    let symbol = EFFORT_SYMBOLS
        .iter()
        .find(|(known, _)| *known == level)
        .map(|(_, symbol)| *symbol);
    let format = context.settings["effort"]["format"]
        .as_str()
        .unwrap_or("full");
    Some(match (symbol, format) {
        (None, _) | (Some(_), "text") => name,
        (Some(symbol), "symbol") => symbol.to_owned(),
        (Some(symbol), _) => format!("{symbol} {name}"),
    })
}

/// The provider a launch selected, or the label the settings give in its place, with the provider account's email and plan when it has them.
pub fn provider_segment(context: &Context<'_>) -> Option<String> {
    let named = context.settings["provider"]["name"].as_str().unwrap_or("");
    let label = if named.is_empty() {
        context.summary_text("provider")?
    } else {
        named
    };
    let account: Vec<&str> = ["providerAccountEmail", "providerPlan"]
        .iter()
        .filter_map(|key| context.summary_text(key))
        .collect();
    Some(if account.is_empty() {
        label.to_owned()
    } else {
        format!("{label} \u{b7} {}", account.join(" \u{b7} "))
    })
}

/// The identity that launched the session, with its label beside the name when it has one, or `None` when the name would only repeat an account already named and there is no label to add.
pub fn identity_segment(context: &Context<'_>) -> Option<String> {
    let identity = context.summary_text("identity")?;
    if let Some(label) = context.summary_text("identityLabel") {
        return Some(format!("{identity} ({label})"));
    }
    let provider = context.summary_text("provider");
    (provider.is_some()
        && Some(identity) != context.summary_text("providerAccountEmail")
        && Some(identity) != context.summary_text("loginAccountEmail"))
    .then(|| identity.to_owned())
}

/// The directory the session is working in: the client's `cwd`, else its workspace's `current_dir`.
fn working_directory(payload: &Value) -> Option<&str> {
    let cwd = payload.get("cwd").and_then(Value::as_str).or_else(|| {
        payload
            .get("workspace")
            .and_then(|workspace| workspace.get("current_dir"))
            .and_then(Value::as_str)
    });
    cwd.filter(|directory| !directory.is_empty())
}

/// The directories added to the session as `+name` each, the form the project segment carries them in.
fn inline_added_dirs(context: &Context<'_>) -> Option<String> {
    let dirs: Vec<String> = context
        .payload
        .get("workspace")
        .and_then(|workspace| workspace.get("added_dirs"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|dir| dir.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let (names, more) = added_dir_names(&dirs);
    let mut drawn: Vec<String> = names.iter().map(|name| format!("+{name}")).collect();
    if more > 0 {
        drawn.push(context.t("more", &[("count", more.to_string())]));
    }
    (!drawn.is_empty()).then(|| {
        drawn
            .iter()
            .map(|text| context.paint("label", text))
            .collect::<Vec<_>>()
            .join(" ")
    })
}

/// The project the session is in: the working directory's last levels, then the directories added to the session when `project.addedDirsLayout` is `inline`. `None` when the client names no directory and none was added.
pub fn project_segment(context: &Context<'_>) -> Option<String> {
    let levels = match context.settings["project"]["pathLevels"]
        .as_str()
        .unwrap_or("1")
    {
        "full" => PathLevels::Full,
        count => PathLevels::Last(count.parse().unwrap_or(1)),
    };
    let path = working_directory(context.payload).map(|cwd| format_project_path(cwd, levels));
    let added = if context.settings["project"]["addedDirsLayout"].as_str() == Some("inline") {
        inline_added_dirs(context)
    } else {
        None
    };
    let parts: Vec<String> = [path, added].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// A session's cost and where it came from: `native` is the client's own figure, `estimate` one priced from the door's usage log.
pub struct SessionCost {
    pub usd: f64,
    pub native: bool,
}

/// Whether a model id names a cloud platform's own copy of a model, whose bill is the platform's and not the client's.
fn is_cloud_model_id(model_id: Option<&str>) -> bool {
    model_id.is_some_and(|id| is_bedrock_model_id(Some(id)) || id.contains('@'))
}

/// The cost to draw for the session. A direct session draws the client's own figure, else the door's estimate. A routed session draws nothing unless `cost.routed` is set, then the door's estimate, else the client's figure when it is positive.
pub fn resolve_session_cost(context: &Context<'_>) -> Option<SessionCost> {
    let native = context
        .payload
        .get("cost")
        .and_then(|cost| cost.get("total_cost_usd"))
        .and_then(Value::as_f64);
    let door = context.summary.get("doorCostUsd").and_then(Value::as_f64);
    let model_id = context
        .payload
        .get("model")
        .and_then(|model| model.get("id"))
        .and_then(Value::as_str);
    let routed = context.summary_text("provider").is_some() || is_cloud_model_id(model_id);
    if !routed {
        return native
            .map(|usd| SessionCost { usd, native: true })
            .or_else(|| door.map(|usd| SessionCost { usd, native: false }));
    }
    if context.settings["cost"]["routed"].as_bool() != Some(true) {
        return None;
    }
    door.map(|usd| SessionCost { usd, native: false })
        .or_else(|| {
            native
                .filter(|usd| *usd > 0.0)
                .map(|usd| SessionCost { usd, native: true })
        })
}

/// The session's cost, as `Cost $1.23` for the client's own figure or `Est. $1.23` for one priced from the door's usage log.
pub fn cost_segment(context: &Context<'_>) -> Option<String> {
    let cost = resolve_session_cost(context)?;
    Some(context.t(
        if cost.native {
            "cost.session"
        } else {
            "cost.estimated"
        },
        &[("amount", format_usd(cost.usd))],
    ))
}

/// The multiplier of a rate-limit tier: `default_claude_max_20x` carries `20`.
fn tier_multiplier(tier: Option<&str>) -> Option<&str> {
    let tier = tier?;
    let (_, digits_x) = tier.rsplit_once('_')?;
    let digits = digits_x
        .strip_suffix('x')
        .or_else(|| digits_x.strip_suffix('X'))?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(digits)
}

/// The Max plan's name by its rate-limit multiplier.
fn max_plan_label(multiplier: Option<&str>) -> String {
    match multiplier {
        None | Some("5") => "Max".to_owned(),
        Some("20") => "Ultra".to_owned(),
        Some(other) => format!("Max {other}x"),
    }
}

/// Anthropic's rate-limit tier names as the plan name a person knows them by.
fn plan_label_of(tier: Option<&str>) -> Option<String> {
    let tier = tier.filter(|tier| !tier.is_empty())?;
    let cleaned = tier.strip_prefix("default_").unwrap_or(tier);
    if cleaned == "free" {
        return Some("Free".to_owned());
    }
    if let Some(multiplier) = cleaned
        .strip_prefix("claude_max_")
        .and_then(|rest| rest.strip_suffix('x'))
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Some(max_plan_label(Some(multiplier)));
    }
    match cleaned {
        "claude_max" => Some(max_plan_label(None)),
        "claude_pro" => Some("Pro".to_owned()),
        other => Some(other.to_owned()),
    }
}

/// The plan a login account is on, from its organisation type, seat and rate-limit tier.
fn account_plan_label(context: &Context<'_>) -> Option<String> {
    let tier = context.summary_text("loginRateLimitTier");
    match context.summary_text("loginOrganizationType") {
        None => plan_label_of(tier),
        Some("claude_max") => Some(max_plan_label(tier_multiplier(tier))),
        Some("claude_pro") => Some("Pro".to_owned()),
        Some("claude_team") => Some(
            match context.summary_text("loginSeatTier") {
                Some("team_standard") => "Team Standard",
                Some("team_tier_1") => "Team Premium",
                _ => "Team",
            }
            .to_owned(),
        ),
        Some("claude_enterprise") => Some("Enterprise".to_owned()),
        Some(other) => Some(other.to_owned()),
    }
}

/// The account's email address cut to `length` graphemes with an ellipsis after a cut one; `0` keeps it whole.
fn truncated_user(email: &str, length: usize) -> String {
    let characters = graphemes_of(email);
    if length == 0 || characters.len() <= length {
        email.to_owned()
    } else {
        format!("{}\u{2026}", characters[..length].concat())
    }
}

/// The login account the session runs as, with its organisation and plan, or `None` when it adds nothing beside the provider's own account.
pub fn account_segment(context: &Context<'_>) -> Option<String> {
    let provider = context.summary_text("provider");
    let login_plan = if provider.is_none() {
        context
            .summary_text("loginPlan")
            .map(str::to_owned)
            .or_else(|| account_plan_label(context))
    } else {
        None
    };
    let organisation_type = context.summary_text("loginOrganizationType");
    let organisation = if matches!(organisation_type, Some("claude_team" | "claude_enterprise")) {
        context
            .summary_text("loginOrganizationName")
            .map(str::to_owned)
    } else {
        None
    };
    let user_length = context.settings["account"]["userLength"]
        .as_u64()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or(0);
    let user = context
        .summary_text("loginAccountEmail")
        .map(|email| truncated_user(email, user_length));
    let names_login = (context.summary_text("loginAccountEmail").is_some()
        && context.summary_text("loginAccountEmail")
            != context.summary_text("providerAccountEmail"))
        || provider.is_none();
    let parts: Vec<String> = context.settings["account"]["parts"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|part| match part {
            "user" => user.clone(),
            "organisation" => organisation.clone(),
            "plan" => login_plan.clone(),
            _ => None,
        })
        .collect();
    (names_login && !parts.is_empty()).then(|| parts.join(" \u{b7} "))
}

/// Whether a dynamic mode's choice names its provider beside the served model: the choice could cross providers, or routing by name left the launch's provider.
fn choice_names_provider(summary: &Value) -> bool {
    let Some(choice) = summary.get("modelChoice") else {
        return false;
    };
    choice["providers"]
        .as_array()
        .is_some_and(|providers| providers.len() > 1)
        || summary
            .get("routedTarget")
            .is_some_and(|target| !target.is_null())
}

/// The target the last request was served by, or `None` when routing did not leave the launch's provider or a dynamic mode's arrow already names it.
pub fn route_segment(context: &Context<'_>) -> Option<String> {
    let target = context.summary_text("routedTarget")?;
    (!choice_names_provider(context.summary))
        .then(|| context.t("route.via", &[("target", target.to_owned())]))
}

fn is_claude_model_id(id: &str) -> bool {
    let lower = id.to_lowercase();
    lower.starts_with("claude-") || lower.starts_with("anthropic.")
}

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// Whether `inner` holds the word `context` in any case.
fn mentions_context_word(inner: &str) -> bool {
    let lower = inner.to_lowercase();
    lower.match_indices("context").any(|(at, word)| {
        let before = lower[..at].chars().next_back();
        let after = lower[at + word.len()..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    })
}

/// A model name written as `format` asks: a context-window suffix such as `(1M context)` is dropped for compact and short, and short also drops a leading `Claude`.
fn format_model_name(name: &str, format: &str) -> String {
    if format == "full" {
        return name.to_owned();
    }
    let mut without = name.to_owned();
    let mut search_from = 0;
    while let Some(open) = without[search_from..].find('(').map(|at| search_from + at) {
        let Some(close) = without[open..].find(')').map(|at| open + at) else {
            break;
        };
        if mentions_context_word(&without[open + 1..close]) {
            let start = without[..open].trim_end_matches(is_js_space).len();
            without.replace_range(start..=close, "");
            break;
        }
        search_from = open + 1;
    }
    let without = without.trim_matches(is_js_space).to_owned();
    if format != "short" {
        return without;
    }
    let lower = without.to_lowercase();
    match lower.strip_prefix("claude") {
        Some(rest) if rest.starts_with(is_js_space) => {
            without[6..].trim_start_matches(is_js_space).to_owned()
        }
        _ => without,
    }
}

/// The name the segment draws and where it came from.
fn model_name_of(context: &Context<'_>, client_name: Option<&str>) -> Option<(String, bool)> {
    let model = &context.settings["model"];
    let over = model["override"].as_str().unwrap_or("");
    if !over.is_empty() {
        return Some((over.to_owned(), false));
    }
    let source = model["source"].as_str().unwrap_or("client");
    let format = model["format"].as_str().unwrap_or("full");
    if source != "client"
        && let Some(served) = context.served_model
        && (source == "transcript" || !is_claude_model_id(served))
    {
        return Some((format_model_name(served, format), true));
    }
    client_name.map(|name| (format_model_name(name, format), false))
}

/// The model's name as the segment draws it, with a dynamic mode's choice beside it, or `None` when no name is known.
fn model_name(context: &Context<'_>, client_name: Option<&str>) -> Option<String> {
    let (name, is_served) = model_name_of(context, client_name)?;
    if name.is_empty() {
        return None;
    }
    let Some(choice) = context
        .summary
        .get("modelChoice")
        .filter(|choice| !choice.is_null())
    else {
        return Some(name);
    };
    if is_served {
        return Some(name);
    }
    let served = choice["served"].as_str().unwrap_or("");
    let provider = choice["provider"].as_str().unwrap_or("");
    Some(if choice_names_provider(context.summary) {
        format!("{name} -> {provider}/{served}")
    } else {
        format!("{name} -> {served}")
    })
}

/// The model the session is on, followed by the platform label drawn beside it when one is detected and `model.platform` is on.
pub fn model_segment(context: &Context<'_>, client_name: Option<&str>) -> Option<String> {
    let name = model_name(context, client_name);
    let antigravity = context.payload.get("product").and_then(Value::as_str) == Some("antigravity");
    let model_id = context
        .payload
        .get("model")
        .and_then(|model| model.get("id"))
        .and_then(Value::as_str);
    let platform: Option<ModelPlatform> =
        if context.settings["model"]["platform"].as_bool() == Some(true) && !antigravity {
            model_platform_of(context.env, model_id)
        } else {
            None
        };
    match (name, platform) {
        (name, None) => name,
        (None, Some(platform)) => Some(platform.label().to_owned()),
        (Some(name), Some(platform)) => Some(format!("{name} | {}", platform.label())),
    }
}

/// A model id written the way a person says it: `claude-opus-4-7` is `Opus 4.7`, a bare family alias is capitalised, and any other id loses only a leading `claude-`.
fn prettify_model_id(id: &str) -> String {
    match parse_claude_model_id(id) {
        None => {
            let lower = id.to_lowercase();
            if lower.starts_with("claude-") {
                id[7..].to_owned()
            } else {
                id.to_owned()
            }
        }
        Some(model) => {
            let mut family = model.family.chars();
            let capital: String = family
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + family.as_str())
                .unwrap_or_default();
            model
                .version
                .map_or(capital.clone(), |version| format!("{capital} {version}"))
        }
    }
}

/// The advisor model, as the settings name it or else as the session's transcript records it once `/advisor` is set.
pub fn advisor_segment(context: &Context<'_>) -> Option<String> {
    let over = context.settings["advisor"]["override"]
        .as_str()
        .unwrap_or("");
    if !over.is_empty() {
        return Some(context.t("advisor.name", &[("name", over.to_owned())]));
    }
    let advisor = bounded_display_text(&prettify_model_id(context.advisor_model?));
    (!advisor.is_empty()).then(|| context.t("advisor.name", &[("name", advisor)]))
}

/// How long the session has run, from the first timestamp in its transcript, or `None` when the transcript has none.
pub fn duration_segment(context: &Context<'_>) -> Option<String> {
    let started = context.transcript?["session"]["startedAtMs"].as_f64()?;
    Some(format!(
        "\u{23F1}\u{FE0F}  {}",
        format_elapsed(context.now_ms - started)
    ))
}

/// The name `/rename` gave the session, else the name Claude Code generated for it, or `None` when the transcript holds neither.
pub fn session_name_segment(context: &Context<'_>) -> Option<String> {
    context.transcript?["session"]["title"]
        .as_str()
        .map(str::to_owned)
}

/// The directories added to the session on a line of their own, when `project.addedDirsLayout` is `row`; the project segment carries them otherwise.
pub fn added_dirs_row(context: &Context<'_>) -> RowOutput {
    let dirs: Vec<String> = context
        .payload
        .get("workspace")
        .and_then(|workspace| workspace.get("added_dirs"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|dir| dir.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let (names, more) = added_dir_names(&dirs);
    if context.settings["project"]["addedDirsLayout"].as_str() != Some("row") || names.is_empty() {
        return RowOutput::Lines(Vec::new());
    }
    let label = |text: &str| context.paint("label", text);
    let mut drawn: Vec<String> = names.iter().map(|name| label(name)).collect();
    if more > 0 {
        drawn.push(label(&context.t("more", &[("count", more.to_string())])));
    }
    let separator = label(&context.t("list.separator", &[]));
    let line = write_around(
        context.language(),
        "addedDirs.label",
        &drawn.join(&separator),
        &label,
        None,
    )
    .unwrap_or_default();
    RowOutput::Lines(vec![line])
}

/// Everything a bar needs to draw itself later, owned: the colours, the bands and the bar's own choices.
struct OwnedBarStyle {
    colours: Value,
    enabled: bool,
    bands: Bands,
    ok_role: OkRole,
    gradient: Gradient,
    band_fraction: Option<f64>,
    filled: String,
    empty: String,
}

impl OwnedBarStyle {
    fn of(context: &Context<'_>, ok_role: OkRole) -> Self {
        let bands = &context.settings["bands"];
        Self {
            colours: context.settings["colours"].clone(),
            enabled: context.colour_enabled,
            bands: Bands {
                warn_at: bands["warnAt"].as_f64().unwrap_or(70.0),
                critical_at: bands["criticalAt"].as_f64().unwrap_or(90.0),
            },
            ok_role,
            band_fraction: None,
            gradient: match context.settings["bar"]["gradient"].as_str() {
                Some("use") => Gradient::Use,
                Some("width") => Gradient::Width,
                _ => Gradient::Off,
            },
            filled: context.settings["bar"]["filled"]
                .as_str()
                .unwrap_or("\u{2588}")
                .to_owned(),
            empty: context.settings["bar"]["empty"]
                .as_str()
                .unwrap_or("\u{2591}")
                .to_owned(),
        }
    }

    /// Runs `with` over the style as the drawing functions take it.
    fn with_style<T>(&self, with: impl FnOnce(&BarStyle<'_>) -> T) -> T {
        let colours = self.colours.clone();
        let lookup = move |name: &str| match colours.get(name)? {
            Value::Number(number) => number
                .as_u64()
                .and_then(|index| u32::try_from(index).ok())
                .map(ColourSetting::Index),
            Value::String(text) => Some(ColourSetting::Text(text.clone())),
            _ => None,
        };
        let palette = Palette {
            colours: &lookup,
            enabled: self.enabled,
        };
        let style = BarStyle {
            bands: self.bands,
            palette: &palette,
            ok_role: self.ok_role,
            gradient: self.gradient,
            band_fraction: self.band_fraction,
            filled: &self.filled,
            empty: &self.empty,
        };
        with(&style)
    }
}

/// The machine's memory in use, as a bar with the figures beside it.
pub fn memory_row(context: &Context<'_>) -> RowOutput {
    let mut cells = Vec::new();
    if let Some((used, total)) = context.memory_use.filter(|(_, total)| *total > 0.0) {
        let style = OwnedBarStyle::of(context, OkRole::Usage);
        let fraction = (used / total).clamp(0.0, 1.0);
        let percent = style.with_style(|bar| {
            with_color(
                &status_color(fraction, true, bar),
                &format!("{}%", written_percent(fraction * 100.0)),
            )
        });
        let prefix = context.paint("label", &format!("{} ", context.t("memory.label", &[])));
        let suffix = format!(
            " {percent} ({} / {})",
            format_bytes(used),
            format_bytes(total)
        );
        cells.push(BarCell {
            prefix,
            suffix,
            draw: Box::new(move |width| style.with_style(|bar| draw_bar(fraction, width, bar))),
        });
    }
    RowOutput::Bars(cells)
}

/// How many times the session's context has been compacted, counted from the transcript's compaction markers; nothing is drawn until the first.
pub fn compactions_row(context: &Context<'_>) -> RowOutput {
    let Some(transcript) = context.transcript else {
        return RowOutput::Lines(Vec::new());
    };
    let count = transcript["session"]["compactions"].as_f64().unwrap_or(0.0);
    if count == 0.0 {
        return RowOutput::Lines(Vec::new());
    }
    let complete = transcript["complete"].as_bool().unwrap_or(false);
    let shown = format!("{count}{}", if complete { "" } else { "+" });
    RowOutput::Lines(vec![context.paint(
        "label",
        &context.t("compactions.label", &[("count", shown)]),
    )])
}

/// The tokens the whole session has used, summed over every response in its transcript, with the input, output and cache shares beside the total.
pub fn tokens_row(context: &Context<'_>) -> RowOutput {
    let Some(transcript) = context.transcript else {
        return RowOutput::Lines(Vec::new());
    };
    let tokens = &transcript["tokens"];
    let count = |key: &str| tokens[key].as_f64().unwrap_or(0.0);
    let total = count("inputTokens")
        + count("outputTokens")
        + count("cacheCreationTokens")
        + count("cacheReadTokens");
    if total == 0.0 {
        return RowOutput::Lines(Vec::new());
    }
    let mut parts = vec![
        context.t(
            "tokens.input",
            &[("count", format_tokens(count("inputTokens")))],
        ),
        context.t(
            "tokens.output",
            &[("count", format_tokens(count("outputTokens")))],
        ),
    ];
    let cached = count("cacheCreationTokens") + count("cacheReadTokens");
    if cached > 0.0 {
        parts.push(context.t("tokens.cache", &[("count", format_tokens(cached))]));
    }
    let complete = transcript["complete"].as_bool().unwrap_or(false);
    let summary = context.t(
        "tokens.summary",
        &[
            (
                "total",
                format!(
                    "{}{}",
                    format_tokens(total),
                    if complete { "" } else { "+" }
                ),
            ),
            ("parts", parts.join(&context.t("list.separator", &[]))),
        ],
    );
    RowOutput::Lines(vec![context.paint("label", &summary)])
}

/// Under one percent a single decimal hides most of the figure (a saving of 0.01% would read 0.0%), so it gets two.
const ONE_PERCENT: f64 = 1.0;

/// What headroom saved this session, as tokens, percentage and dollars; each figure is left out when the proxy did not report it, and the segment is `None` when the session does not go through headroom or none was reported.
pub fn headroom_segment(context: &Context<'_>) -> Option<String> {
    let stats = context
        .summary
        .get("headroom")
        .filter(|stats| stats.is_object())?;
    let figure = |key: &str| stats.get(key).and_then(Value::as_f64);
    let overall = figure("savingsPercent").map(|percent| {
        let digits = if percent < ONE_PERCENT { 2 } else { 1 };
        context.t(
            "headroom.overall",
            &[("percent", to_fixed(percent, digits))],
        )
    });
    let parts: Vec<String> = [
        figure("tokensSaved")
            .map(|tokens| context.t("headroom.saved", &[("tokens", format_tokens(tokens))])),
        overall,
        figure("savingsUsd").map(|usd| format!("${}", to_fixed(usd, 2))),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        return None;
    }
    Some(context.t("headroom.label", &[("parts", parts.join(" \u{B7} "))]))
}

const DONE_MARK: &str = "\u{2713}";
const ACTIVE_MARK: &str = "\u{25B8}";
const ROW_ELLIPSIS: &str = "\u{2026}";
const TODO_ELLIPSIS: &str = "...";
/// The most columns of the active todo's words the row draws: more than this is a paragraph the line has no room for.
const MAX_TODO_COLUMNS: i64 = 50;
/// The fewest columns worth cutting words to: the ellipsis and one character before it.
const MIN_TODO_COLUMNS: i64 = 4;

impl Context<'_> {
    fn marked_line(&self, mark: &str, text: &str) -> String {
        self.t(
            "mark.line",
            &[("mark", mark.to_owned()), ("text", text.to_owned())],
        )
    }
}

/// The todo list's progress on one line: the item in progress with how many of the items are done, or that all are. A list with items still to do and none in progress, an empty list and a session with no transcript to read draw nothing. The progress is always drawn whole, and the words give way to it.
pub fn todos_row(context: &Context<'_>) -> RowOutput {
    let none = RowOutput::Lines(Vec::new());
    let todos: &[Value] = context
        .transcript
        .and_then(|transcript| transcript["todos"].as_array())
        .map_or(&[], Vec::as_slice);
    let status = |todo: &Value| todo["status"].as_str().map(str::to_owned);
    let done = todos
        .iter()
        .filter(|todo| status(todo).as_deref() == Some("completed"))
        .count();
    let active = todos
        .iter()
        .find(|todo| status(todo).as_deref() == Some("in_progress"));
    let all_done = !todos.is_empty() && done == todos.len();
    if active.is_none() && !all_done {
        return none;
    }
    let progress_text = context.t(
        "todos.progress",
        &[
            ("done", done.to_string()),
            ("total", todos.len().to_string()),
        ],
    );
    let mark = if active.is_none() {
        context.paint("context", DONE_MARK)
    } else {
        context.paint("warning", ACTIVE_MARK)
    };
    let taken = string_width(&context.marked_line(DONE_MARK, "")) + string_width(&progress_text);
    let room = MAX_TODO_COLUMNS.min(
        i64::try_from(context.width).unwrap_or(i64::MAX) - i64::try_from(taken).unwrap_or(i64::MAX),
    );
    let words = match (room < MIN_TODO_COLUMNS, active) {
        (true, _) => String::new(),
        (false, None) => truncate_with_ellipsis(
            &context.t("todos.allComplete", &[]),
            usize::try_from(room).unwrap_or(0),
            TODO_ELLIPSIS,
        ),
        (false, Some(todo)) => {
            let content = todo["content"]
                .as_str()
                .map_or_else(|| context.t("todos.untitled", &[]), str::to_owned);
            truncate_with_ellipsis(&content, usize::try_from(room).unwrap_or(0), TODO_ELLIPSIS)
        }
    };
    let label = |text: &str| context.paint("label", text);
    let progress = if words.is_empty() {
        paint_core(progress_text.trim_start(), &label)
    } else {
        format!("{words}{}", paint_core(&progress_text, &label))
    };
    RowOutput::Lines(vec![truncate_with_ellipsis(
        &context.marked_line(&mark, &progress),
        context.width,
        ROW_ELLIPSIS,
    )])
}

/// The most columns of a skill's or an MCP server's name the rows draw: a name is a short identifier, so one wider than this is a long path or a mistake, and it must not push the others off the line.
const MAX_NAME_COLUMNS: usize = 64;
/// The most names a list row draws before it counts the rest.
const MAX_NAMES_SHOWN: usize = 4;

/// The line of a list of names: a marker, the title and how many there are (followed by a plus while the count may be short), then the first names and a count of the rest, packed onto lines of the width.
fn name_list_row(context: &Context<'_>, id: &str, facts: &Value, complete: bool) -> RowOutput {
    let names: Vec<&str> = facts["names"].as_array().map_or_else(Vec::new, |names| {
        names.iter().filter_map(Value::as_str).collect()
    });
    if names.is_empty() {
        return RowOutput::Lines(Vec::new());
    }
    let total = facts["total"].as_f64().unwrap_or(0.0);
    let exact = facts["exact"].as_bool().unwrap_or(false);
    let count_text = format!(
        "{}{}",
        to_fixed(total, 0),
        if complete && exact { "" } else { "+" }
    );
    let counted = context.t("list.count", &[("count", count_text)]);
    let label = |text: &str| context.paint("label", text);
    let plain = |text: &str| text.to_owned();
    let around = |value: &str, paint: &dyn Fn(&str) -> String, count: &str| {
        write_around(context.language(), id, value, paint, Some(count)).unwrap_or_default()
    };
    let head_columns = string_width(&context.marked_line(DONE_MARK, &around("", &plain, &counted)));
    let paint_name = |name: &str, columns: usize| {
        context.paint(
            "activity",
            &truncate_with_ellipsis(name, columns, ROW_ELLIPSIS),
        )
    };
    let first = paint_name(
        names[0],
        MAX_NAME_COLUMNS.min(context.width.saturating_sub(head_columns).max(1)),
    );
    let rest: Vec<String> = names
        .iter()
        .skip(1)
        .take(MAX_NAMES_SHOWN - 1)
        .map(|name| paint_name(name, MAX_NAME_COLUMNS.min(context.width)))
        .collect();
    let hidden = total - 1.0 - rest.len() as f64;
    let mut items = rest;
    if hidden > 0.0 {
        items.push(label(&context.t("more", &[("count", to_fixed(hidden, 0))])));
    }
    let mark = context.paint("context", DONE_MARK);
    let head = context.marked_line(&mark, &around(&first, &plain, &label(&counted)));
    let separator = context.t("list.separator", &[]);
    let mut texts = vec![head];
    texts.extend(items);
    RowOutput::Lines(
        pack_lines(&texts, context.width, &separator)
            .iter()
            .map(|line| truncate_with_ellipsis(&line.join(&separator), context.width, ROW_ELLIPSIS))
            .collect(),
    )
}

/// The skills the session has used, once each in the order first used; nothing is drawn before a skill has been used, or without a transcript to read.
pub fn skills_row(context: &Context<'_>) -> RowOutput {
    context.transcript.map_or_else(
        || RowOutput::Lines(Vec::new()),
        |transcript| {
            name_list_row(
                context,
                "skills.label",
                &transcript["skills"],
                transcript["complete"].as_bool().unwrap_or(false),
            )
        },
    )
}

/// The MCP servers the session has used a tool of, once each in the order first used.
pub fn mcp_row(context: &Context<'_>) -> RowOutput {
    context.transcript.map_or_else(
        || RowOutput::Lines(Vec::new()),
        |transcript| {
            name_list_row(
                context,
                "mcp.label",
                &transcript["mcpServers"],
                transcript["complete"].as_bool().unwrap_or(false),
            )
        },
    )
}

const RUNNING_MARK: &str = "\u{25D0}";
/// The most running calls the row names: a session runs a few at once, and the newest are the ones a person is waiting on.
const MAX_RUNNING_SHOWN: usize = 2;
/// The columns a running call's target gets.
const TARGET_COLUMNS: usize = 20;
const DIRECTORY_ELLIPSIS: &str = ".../";
const FILE_ELLIPSIS: &str = "...";

/// Whether `name` is an MCP server's tool, `mcp__<server>__<tool>`.
fn is_mcp_tool_name(name: &str) -> bool {
    name.strip_prefix("mcp__").is_some_and(|rest| {
        rest.match_indices("__")
            .any(|(at, _)| at >= 1 && at + 2 < rest.len())
    })
}

/// A tool's name for a limit of `max_columns` columns (0 for none) and the `available` columns the line has for it: a tool of an MCP server is shown by its own name once a limit is set, and a name wider than the limit or the columns available ends in an ellipsis within them.
fn short_tool_name(name: &str, max_columns: usize, available: usize) -> String {
    let own = if max_columns != 0 && is_mcp_tool_name(name) {
        name.rsplit("__").next().unwrap_or(name)
    } else {
        name
    };
    truncate_with_ellipsis(
        own,
        if max_columns == 0 {
            available
        } else {
            max_columns.min(available)
        },
        ROW_ELLIPSIS,
    )
}

/// What a running call acts on, cut to the `columns` it has: a file by its name when its whole path does not fit, anything else cut.
fn target_text(name: &str, target: &str, columns: usize) -> String {
    let room = TARGET_COLUMNS.min(columns);
    if !matches!(name, "Read" | "Write" | "Edit") {
        return truncate_with_ellipsis(target, room, ROW_ELLIPSIS);
    }
    let path = target.replace('\\', "/");
    if string_width(&path) <= room {
        return path;
    }
    let file = path.rsplit('/').next().unwrap_or(&path);
    if string_width(DIRECTORY_ELLIPSIS) + string_width(file) > room {
        truncate_with_ellipsis(file, room, FILE_ELLIPSIS)
    } else {
        format!("{DIRECTORY_ELLIPSIS}{file}")
    }
}

/// What the session's tools are doing, from the latest calls in its transcript: the newest running ones with what each acts on, then the kinds of finished call with how many of each, and a count of the kinds not named, joined by a separator and broken onto further lines where the width needs it.
pub fn tools_row(context: &Context<'_>) -> RowOutput {
    let hide_skills = context.settings["layout"]["rows"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row.as_str() == Some("skills")));
    let all: &[Value] = context
        .transcript
        .and_then(|transcript| transcript["tools"].as_array())
        .map_or(&[], Vec::as_slice);
    let tools: Vec<&Value> = all
        .iter()
        .filter(|tool| !(hide_skills && tool["name"].as_str() == Some("Skill")))
        .collect();
    let name_max = context.settings["tools"]["nameMaxLength"]
        .as_u64()
        .and_then(|max| usize::try_from(max).ok())
        .unwrap_or(0);
    let max_visible = context.settings["tools"]["maxVisible"]
        .as_u64()
        .and_then(|max| usize::try_from(max).ok())
        .unwrap_or(0);
    let label = |text: &str| context.paint("label", text);
    let mark_columns = string_width(&context.marked_line(DONE_MARK, ""));
    let available = context.width.saturating_sub(mark_columns).max(1);
    let running: Vec<&&Value> = tools
        .iter()
        .filter(|tool| tool["status"].as_str() == Some("running"))
        .collect();
    let mut parts: Vec<String> = running[running.len().saturating_sub(MAX_RUNNING_SHOWN)..]
        .iter()
        .map(|tool| {
            let name = short_tool_name(tool["name"].as_str().unwrap_or(""), name_max, available);
            let room = i64::try_from(available).unwrap_or(0)
                - i64::try_from(string_width(&name)).unwrap_or(0)
                - i64::try_from(string_width(
                    &context.t("tools.target", &[("target", String::new())]),
                ))
                .unwrap_or(0);
            let target = match (tool["target"].as_str(), room < 1) {
                (Some(target), false) => target_text(
                    tool["name"].as_str().unwrap_or(""),
                    target,
                    usize::try_from(room).unwrap_or(0),
                ),
                _ => String::new(),
            };
            let shown = if target.is_empty() {
                String::new()
            } else {
                label(&context.t("tools.target", &[("target", target)]))
            };
            context.marked_line(
                &context.paint("warning", RUNNING_MARK),
                &format!("{}{shown}", context.paint("activity", &name)),
            )
        })
        .collect();
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for tool in tools
        .iter()
        .filter(|tool| tool["status"].as_str() != Some("running"))
    {
        let name = tool["name"].as_str().unwrap_or("");
        match kinds.iter_mut().find(|(known, _)| known == name) {
            Some((_, count)) => *count += 1,
            None => kinds.push((name.to_owned(), 1)),
        }
    }
    kinds.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let named = if max_visible == 0 {
        kinds.len()
    } else {
        max_visible.min(kinds.len())
    };
    for (name, count) in &kinds[..named] {
        let count_text = context.t("tools.count", &[("count", count.to_string())]);
        let shown = short_tool_name(
            name,
            name_max,
            available.saturating_sub(string_width(&count_text)).max(1),
        );
        parts.push(context.marked_line(
            &context.paint("context", DONE_MARK),
            &format!("{shown}{}", paint_core(&count_text, &label)),
        ));
    }
    if named < kinds.len() {
        parts.push(label(
            &context.t("more", &[("count", (kinds.len() - named).to_string())]),
        ));
    }
    if parts.is_empty() {
        return RowOutput::Lines(Vec::new());
    }
    let fitted: Vec<String> = parts
        .iter()
        .map(|part| truncate_with_ellipsis(part, context.width, ROW_ELLIPSIS))
        .collect();
    RowOutput::Lines(
        pack_lines(&fitted, context.width, SEPARATOR)
            .iter()
            .map(|line| line.join(SEPARATOR))
            .collect(),
    )
}

/// The most agents the row draws, running ones first.
const MAX_AGENTS_SHOWN: usize = 3;
/// The most finished agents drawn, and how long after it ended one is still worth a line.
const MAX_RECENT_FINISHED: usize = 2;
const FINISHED_RETENTION_MS: f64 = 60_000.0;
/// The most columns of an agent's type and description the row gives them.
const TYPE_COLUMNS: usize = 24;
const DESCRIPTION_COLUMNS: i64 = 40;
const DESCRIPTION_ELLIPSIS: &str = "...";
const MIN_DESCRIPTION_COLUMNS: i64 = 4;

/// An agent's model as a short label: a Claude model id is its family and version, an alias stays as it is, and any other id is kept whole.
fn model_label(model: Option<&str>) -> Option<String> {
    let mut id = model?;
    if id.ends_with(']')
        && let Some(open) = id[..id.len() - 1].rfind('[')
        && !id[open + 1..id.len() - 1].contains(']')
    {
        id = &id[..open];
    }
    let id = id.trim();
    if id.is_empty() || id.eq_ignore_ascii_case("claude-") {
        return None;
    }
    Some(parse_claude_model_id(id).map_or_else(
        || id.to_owned(),
        |parsed| {
            format!(
                "{}{}",
                parsed.family,
                parsed
                    .version
                    .map_or_else(String::new, |version| format!("-{version}"))
            )
        },
    ))
}

fn agent_line(context: &Context<'_>, agent: &Value) -> String {
    let running = agent["status"].as_str() == Some("running");
    let marker = if running {
        context.paint("warning", RUNNING_MARK)
    } else {
        context.paint("context", DONE_MARK)
    };
    let started = agent["startedAtMs"].as_f64().unwrap_or(context.now_ms);
    let ended = agent["endedAtMs"].as_f64().unwrap_or(context.now_ms);
    let time_text = context.t(
        "agents.elapsed",
        &[("time", format_span((ended - started).max(0.0)))],
    );
    let width = context.width;
    let fixed = string_width(&context.marked_line(DONE_MARK, "")) + string_width(&time_text);
    let default_type = context.t("agents.defaultType", &[]);
    let kind = truncate_with_ellipsis(
        agent["type"].as_str().unwrap_or(&default_type),
        TYPE_COLUMNS.min(width.saturating_sub(fixed).max(1)),
        ROW_ELLIPSIS,
    );
    let model_text = model_label(agent["model"].as_str()).map_or_else(String::new, |model| {
        context.t("agents.model", &[("model", model)])
    });
    let show_model =
        !model_text.is_empty() && fixed + string_width(&kind) + string_width(&model_text) <= width;
    let used = fixed
        + string_width(&kind)
        + if show_model {
            string_width(&model_text)
        } else {
            0
        };
    let introduction =
        string_width(&context.t("agents.description", &[("description", String::new())]));
    let room = DESCRIPTION_COLUMNS.min(
        i64::try_from(width).unwrap_or(0)
            - i64::try_from(used).unwrap_or(0)
            - i64::try_from(introduction).unwrap_or(0),
    );
    let label = |text: &str| context.paint("label", text);
    let description = match (
        agent["description"].as_str(),
        room < MIN_DESCRIPTION_COLUMNS,
    ) {
        (Some(description), false) => label(&context.t(
            "agents.description",
            &[(
                "description",
                truncate_with_ellipsis(
                    description,
                    usize::try_from(room).unwrap_or(0),
                    DESCRIPTION_ELLIPSIS,
                ),
            )],
        )),
        _ => String::new(),
    };
    let model = if show_model {
        paint_core(&model_text, &label)
    } else {
        String::new()
    };
    let line = context.marked_line(
        &marker,
        &format!(
            "{}{model}{description}{}",
            context.paint("agent", &kind),
            paint_core(&time_text, &label)
        ),
    );
    truncate_with_ellipsis(&line, width, ROW_ELLIPSIS)
}

/// The session's agents, one line each: the running ones first, then those that finished in the last minute, at most three together.
pub fn agents_row(context: &Context<'_>) -> RowOutput {
    let all: &[Value] = context
        .transcript
        .and_then(|transcript| transcript["agents"].as_array())
        .map_or(&[], Vec::as_slice);
    let running: Vec<&Value> = all
        .iter()
        .filter(|agent| agent["status"].as_str() == Some("running"))
        .collect();
    let running = &running[running.len().saturating_sub(MAX_AGENTS_SHOWN)..];
    let slots = MAX_RECENT_FINISHED.min(MAX_AGENTS_SHOWN - running.len());
    let recent: Vec<&Value> = all
        .iter()
        .filter(|agent| {
            agent["status"].as_str() == Some("completed")
                && agent["endedAtMs"].as_f64().is_some_and(|ended| {
                    ended <= context.now_ms && context.now_ms - ended <= FINISHED_RETENTION_MS
                })
        })
        .collect();
    let shown: Vec<&Value> = running
        .iter()
        .copied()
        .chain(if slots > 0 {
            recent[recent.len().saturating_sub(slots)..].to_vec()
        } else {
            Vec::new()
        })
        .collect();
    RowOutput::Lines(
        shown
            .iter()
            .map(|agent| agent_line(context, agent))
            .collect(),
    )
}

/// The share of the window the client keeps in reserve for compaction, the share held below which none is added and the share from which all of it is.
const AUTOCOMPACT_RESERVE_FRACTION: f64 = 0.165;
const AUTOCOMPACT_RESERVE_RAMP_START: f64 = 0.05;
const AUTOCOMPACT_RESERVE_RAMP_END: f64 = 0.5;
const FULL_PERCENT: f64 = 100.0;
/// Half a percentage point, the distance within which a percentage rounds up to a whole one.
const ROUNDING_HALF_POINT: f64 = 0.5;

/// JavaScript's `Math.round`: half up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// The tokens held against a window, with the reserve the client keeps for compaction added in proportion.
fn buffered_percent(tokens: f64, window: f64) -> f64 {
    let held = tokens / window;
    let ramp = ((held - AUTOCOMPACT_RESERVE_RAMP_START)
        / (AUTOCOMPACT_RESERVE_RAMP_END - AUTOCOMPACT_RESERVE_RAMP_START))
        .clamp(0.0, 1.0);
    FULL_PERCENT
        .min(((tokens + window * AUTOCOMPACT_RESERVE_FRACTION * ramp) / window) * FULL_PERCENT)
}

fn context_window_tokens(context: &Context<'_>, view: &Value) -> Option<f64> {
    context.settings["context"]["autoCompactWindow"]
        .as_f64()
        .or_else(|| view["contextWindowTokens"].as_f64())
}

/// The percentage of the window in use, as the client reports it or as the settings estimate it, or `None` when there is none to draw.
fn context_used_percent(context: &Context<'_>, view: &Value) -> Option<f64> {
    let settings = &context.settings["context"];
    let tokens = view["contextTotalTokens"].as_f64();
    if let Some(window) = settings["autoCompactWindow"].as_f64() {
        return tokens.map(|held| FULL_PERCENT.min((held / window) * FULL_PERCENT));
    }
    let window = context_window_tokens(context, view);
    let estimate = settings["estimate"].as_str().unwrap_or("never");
    let estimated = match (estimate, tokens, window) {
        ("never", _, _) | (_, None, _) | (_, _, None) => None,
        (_, Some(_), Some(window)) if window <= 0.0 => None,
        ("buffered", Some(held), Some(window)) => Some(buffered_percent(held, window)),
        (_, Some(held), Some(window)) => Some(FULL_PERCENT.min((held / window) * FULL_PERCENT)),
    };
    let reported = view["contextUsedPercentage"].as_f64();
    let reported_unworked = reported == Some(0.0) && tokens.is_some_and(|held| held > 0.0);
    match reported {
        None => estimated,
        Some(_) if reported_unworked && estimated.is_some() => estimated,
        Some(_) => reported,
    }
}

/// The cache hit fraction drawn as a percentage in the colour of its band: a hit ratio is better the higher it is.
fn cache_hit_text(context: &Context<'_>, hit_fraction: f64, style: &OwnedBarStyle) -> String {
    let clamped = hit_fraction.clamp(0.0, 1.0);
    let percent = style.with_style(|bar| {
        with_color(
            &status_color(clamped, false, bar),
            &format!("{}%", to_fixed(clamped * FULL_PERCENT, 0)),
        )
    });
    format!(
        " ({})",
        context.t("context.cacheShare", &[("percent", percent)])
    )
}

/// The prompt cache's hit percentage, preferring the client's own request-level hit ratio over the last request's share of prompt tokens read from cache.
fn cache_share_text(context: &Context<'_>, view: &Value, style: &OwnedBarStyle) -> String {
    if let Some(ratio) = view["cacheHitRatio"]
        .as_f64()
        .filter(|ratio| ratio.is_finite())
    {
        return cache_hit_text(context, ratio, style);
    }
    let read = view["cacheReadTokens"].as_f64().unwrap_or(0.0);
    let prompt_total = read + view["freshInputTokens"].as_f64().unwrap_or(0.0);
    if prompt_total > 0.0 && read > 0.0 {
        return cache_hit_text(context, read / prompt_total, style);
    }
    String::new()
}

/// The tokens the last request held, over the input and the cache, or `None` when the frame does not report the last request.
fn breakdown_text(context: &Context<'_>, frame: Option<&Value>) -> Option<String> {
    let usage = frame?.get("current_usage")?.as_object()?;
    let count = |key: &str| usage.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let cached = count("cache_creation_input_tokens") + count("cache_read_input_tokens");
    let text = context.t(
        "context.breakdown",
        &[
            ("input", format_tokens(count("input_tokens"))),
            ("cached", format_tokens(cached)),
        ],
    );
    Some(format!(" ({text})"))
}

/// The context window frame the elements draw from in this render: the payload's own, or one drawn in its place (the transcript's last good frame, or the percentage its newest compaction left), judged by whether the payload's own frame gives a percentage the context row would draw. Worked out once for a render.
pub fn drawn_context_frame(context: &Context<'_>) -> Option<Value> {
    if let Some(drawn) = context.frame.borrow().as_ref() {
        return drawn.clone();
    }
    let payload_view = view_of(context.payload);
    let own_percent = context_used_percent(context, &payload_view);
    let draws_percent = own_percent.is_some_and(|percent| {
        written_percent(percent)
            .parse::<f64>()
            .is_ok_and(|written| written > 0.0)
    });
    let compaction = || {
        let last = context.transcript?.get("session")?.get("lastCompaction")?;
        Some(crate::session::Compaction {
            at_ms: last.get("atMs")?.as_f64()?,
            post_tokens: last.get("postTokens").and_then(Value::as_f64),
        })
    };
    let frame = context_frame_of(
        context.ports,
        context.payload["transcript_path"].as_str(),
        context.payload.get("context_window"),
        draws_percent,
        context.now_ms,
        compaction,
    );
    *context.frame.borrow_mut() = Some(frame.clone());
    frame
}

/// The context window's bar, or its figures alone, written as the settings ask: the tokens held and the percentage in use, the prompt cache's hit share, and from the breakdown threshold the breakdown of the last request.
pub fn context_row(context: &Context<'_>) -> RowOutput {
    let payload_view = view_of(context.payload);
    let settings = &context.settings["context"];
    let shown = settings["bar"].as_str() == Some("shown");
    let frame = drawn_context_frame(context);
    let view = if frame.as_ref() == context.payload.get("context_window") {
        payload_view
    } else {
        let mut merged = payload_view.as_object().cloned().unwrap_or_default();
        for key in [
            "contextUsedPercentage",
            "contextTotalTokens",
            "contextWindowTokens",
            "cacheReadTokens",
            "freshInputTokens",
        ] {
            merged.shift_remove(key);
        }
        if let Value::Object(from_frame) = context_view_of(frame.as_ref()) {
            merged.extend(from_frame);
        }
        Value::Object(merged)
    };
    let Some(percent) = context_used_percent(context, &view) else {
        return if shown {
            RowOutput::Bars(Vec::new())
        } else {
            RowOutput::Lines(Vec::new())
        };
    };
    let plain_style = OwnedBarStyle::of(context, OkRole::Context);
    let warn_at = settings["warnAt"].as_f64().unwrap_or(0.0);
    let critical_at = settings["criticalAt"].as_f64().unwrap_or(0.0);
    let fraction = (percent / FULL_PERCENT).clamp(0.0, 1.0);
    let band_fraction = (js_round(percent) / FULL_PERCENT).clamp(0.0, 1.0);
    let mut style = OwnedBarStyle::of(context, OkRole::Context);
    style.bands = Bands {
        warn_at: warn_at - ROUNDING_HALF_POINT,
        critical_at: critical_at - ROUNDING_HALF_POINT,
    };
    let color = style.with_style(|bar| status_color(band_fraction, true, bar));
    style.band_fraction = Some(band_fraction);
    let window = context_window_tokens(context, &view);
    let tokens = view["contextTotalTokens"].as_f64();
    let held_against_window = tokens
        .zip(window)
        .map(|(held, window)| format!("{}/{}", format_tokens(held), format_tokens(window)));
    let percent_text = with_color(&color, &format!("{}%", written_percent(percent)));
    let mut before_bar: Vec<String> = Vec::new();
    let mut after_bar: Vec<String> = Vec::new();
    match settings["value"].as_str() {
        Some("percent") => after_bar.push(percent_text),
        Some("tokens") => {
            if let Some(held) = held_against_window.or_else(|| tokens.map(format_tokens)) {
                after_bar.push(with_color(&color, &held));
            }
        }
        Some("remaining") => after_bar.push(with_color(
            &color,
            &format!("{}%", written_percent((FULL_PERCENT - percent).max(0.0))),
        )),
        _ => {
            before_bar.extend(held_against_window);
            after_bar.push(percent_text);
        }
    }
    let breakdown_at = settings["breakdownAt"].as_f64().unwrap_or(critical_at);
    let high = if settings["breakdown"].as_str() == Some("critical")
        && js_round(percent) >= breakdown_at
    {
        breakdown_text(context, frame.as_ref())
    } else {
        None
    };
    if !shown && after_bar.is_empty() {
        return RowOutput::Lines(Vec::new());
    }
    let trailer = format!(
        "{}{}",
        cache_share_text(context, &view, &plain_style),
        high.map_or_else(String::new, |text| context.paint("label", &text))
    );
    let mut label_parts = vec![context.t("context.label", &[])];
    label_parts.extend(before_bar);
    let label = label_parts.join(" ");
    if shown {
        let suffix = if after_bar.is_empty() {
            trailer
        } else {
            format!(" {}{trailer}", after_bar.join(" "))
        };
        return RowOutput::Bars(vec![BarCell {
            prefix: context.paint("label", &format!("{label} ")),
            suffix,
            draw: Box::new(move |width| style.with_style(|bar| draw_bar(fraction, width, bar))),
        }]);
    }
    let mut line_parts = vec![context.paint("label", &label)];
    line_parts.extend(after_bar);
    RowOutput::Lines(vec![format!("{}{trailer}", line_parts.join(" "))])
}

impl Context<'_> {
    /// `at_ms` as a wall-clock time under the settings' clock.
    fn clock_text(&self, at_ms: f64) -> String {
        let clock = &self.settings["clock"];
        (self.wall_clock)(
            at_ms,
            self.now_ms,
            clock["seconds"].as_bool().unwrap_or(false),
            clock["hourCycle"].as_str().unwrap_or("auto"),
        )
    }
}

/// The session's start, as a clock time with its day first when it is not today, and the time since its last response, as the parts `sessionTime.parts` names, on one line.
pub fn session_time_row(context: &Context<'_>) -> RowOutput {
    let session = context.transcript.map(|transcript| &transcript["session"]);
    let label = |text: &str| context.paint("label", text);
    let parts: Vec<String> = context.settings["sessionTime"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            let (id, value) = if part.as_str() == Some("started") {
                (
                    "sessionTime.started",
                    context.clock_text(session?["startedAtMs"].as_f64()?),
                )
            } else {
                (
                    "sessionTime.lastReply",
                    format_ago(
                        context.now_ms - session?["lastResponseAtMs"].as_f64()?,
                        context.language(),
                    ),
                )
            };
            write_around(context.language(), id, &value, &label, None).ok()
        })
        .collect();
    if parts.is_empty() {
        return RowOutput::Lines(Vec::new());
    }
    RowOutput::Lines(vec![parts.join(&format!(" {} ", label("\u{2502}")))])
}

/// The least time left on the cache that is called running out, whatever its tier: under a minute is too little to send another request in.
const MIN_WARNING_SECONDS: f64 = 60.0;
/// A cache is running out in the last fifth of its lifetime.
const WARNING_FRACTION_DENOMINATOR: f64 = 5.0;
const MS_PER_SECOND: f64 = 1000.0;

/// When the prompt cache expires, as a clock time and not a countdown: the statusline refreshes while Claude Code is working and not between turns, which is exactly when the cache drains, so a countdown would freeze at whatever it last showed, while a clock time stays true however stale the render is.
pub fn prompt_cache_row(context: &Context<'_>) -> RowOutput {
    let Some(cache) = context
        .transcript
        .map(|transcript| &transcript["session"]["promptCache"])
        .filter(|cache| cache.is_object())
    else {
        return RowOutput::Lines(Vec::new());
    };
    let Some(anchor) = cache["anchorAtMs"].as_f64() else {
        return RowOutput::Lines(Vec::new());
    };
    let ttl = cache["ttlSeconds"]
        .as_f64()
        .or_else(|| context.settings["promptCache"]["ttlSeconds"].as_f64())
        .unwrap_or(0.0);
    let expires = anchor + ttl * MS_PER_SECOND;
    let remaining = expires - context.now_ms;
    let name = context.paint("label", &context.t("promptCache.label", &[]));
    if remaining <= 0.0 {
        let expired = context.paint(
            "label",
            &format!("\u{23F1} {}", context.t("promptCache.expired", &[])),
        );
        return RowOutput::Lines(vec![format!("{name} {expired}")]);
    }
    let warning = ttl.min(MIN_WARNING_SECONDS.max((ttl / WARNING_FRACTION_DENOMINATOR).floor()));
    let role = if remaining <= warning * MS_PER_SECOND {
        "warning"
    } else {
        "context"
    };
    let until = context.t(
        "promptCache.until",
        &[("time", context.clock_text(expires))],
    );
    RowOutput::Lines(vec![format!(
        "{name} {}",
        context.paint(role, &format!("\u{23F1} {until}"))
    )])
}

const FIVE_HOUR_WINDOW_MS: f64 = 5.0 * 3_600_000.0;
const SEVEN_DAY_WINDOW_MS: f64 = 7.0 * 24.0 * 3_600_000.0;
/// Characters a person sees in a per-model window's name that are kept.
const MODEL_WINDOW_NAME_CHARACTERS: usize = 64;
/// Digits a reported percentage is kept to when it is rounded to a whole number: enough decimal places to keep every figure a client reports, and stopping far short of where the representation error of dividing by 100 and multiplying back appears.
const REPORTED_PERCENT_DIGITS: usize = 9;
/// What a window with no usable figure is drawn with in place of its share.
const NO_FIGURE: &str = "--";

/// One quota window as the row draws it.
struct QuotaWindow {
    label: String,
    /// How much of the window is used, as a fraction, or `None` for a window the client reports with no usable figure.
    fraction: Option<f64>,
    resets_at: Option<String>,
    period_ms: Option<f64>,
    /// Whether this is the weekly window of the unified pair, the one `usage.sevenDayThreshold` can hide.
    weekly: bool,
}

/// The seconds until `reset_at`, rounded as the statusline rounds them and never negative, or `None` when there is no reset or it is not a time this reader knows. A time with no zone is local time to ECMAScript and is not read here.
fn seconds_until(reset_at: Option<&str>, now_ms: f64) -> Option<f64> {
    let reset_ms = parse_iso_ms(reset_at?)?;
    Some(js_round((reset_ms - now_ms) / MS_PER_SECOND).max(0.0))
}

/// The share of a window already gone, as a whole percentage, or `None` when the reset instant or the window's length is not known; a window past its reset is wholly gone.
fn elapsed_percent(reset_ms: Option<f64>, period_ms: Option<f64>, now_ms: f64) -> Option<f64> {
    let (reset_ms, period_ms) = (reset_ms?, period_ms?);
    let share = ((now_ms - (reset_ms - period_ms)) / period_ms) * FULL_PERCENT;
    Some(js_round(share).clamp(0.0, FULL_PERCENT))
}

/// Tells when `window` resets, in the words of the language, under `usage.timeFormat`: `1h 30m` (relative), `at 14:30` (absolute, with the day added when it is not today), both joined by a comma, the share of the window already gone, or that share and the wall-clock time. `labelled` introduces a pending reset with `resets in` or `resets at`. Returns the text and whether a reset is still to come.
fn format_reset_time(
    context: &Context<'_>,
    window: &QuotaWindow,
    labelled: bool,
) -> (String, bool) {
    let reset_ms = window.resets_at.as_deref().and_then(parse_iso_ms);
    let seconds_left = seconds_until(window.resets_at.as_deref(), context.now_ms);
    let pending = seconds_left.is_some_and(|seconds| seconds > 0.0);
    let available = context.t("quota.available", &[]);
    let format = context.settings["usage"]["timeFormat"]
        .as_str()
        .unwrap_or("relative");
    if !pending && format != "elapsed" && format != "elapsedAndAbsolute" {
        return (
            if format == "relative" {
                format_duration(seconds_left, &available)
            } else {
                available
            },
            pending,
        );
    }
    let introduced = labelled && pending;
    let relative = format_duration(seconds_left, &available);
    let time = if pending {
        reset_ms.map_or_else(String::new, |at| context.clock_text(at))
    } else {
        String::new()
    };
    let elapsed = elapsed_percent(reset_ms, window.period_ms, context.now_ms);
    let elapsed_text =
        elapsed.map(|percent| context.t("quota.elapsed", &[("percent", to_fixed(percent, 0))]));
    let text = match format {
        "relative" => {
            if introduced {
                context.t("quota.resetsIn", &[("time", relative)])
            } else {
                relative
            }
        }
        "absolute" => context.t(
            if introduced {
                "quota.resetsAt"
            } else {
                "quota.at"
            },
            &[("time", time)],
        ),
        "both" => context.t(
            if introduced {
                "quota.resetsInAt"
            } else {
                "quota.relativeAt"
            },
            &[("relative", relative), ("time", time)],
        ),
        "elapsed" => elapsed_text.unwrap_or_default(),
        _ => match elapsed_text {
            None => {
                if pending {
                    context.t("quota.at", &[("time", time)])
                } else {
                    String::new()
                }
            }
            Some(elapsed) => {
                if pending {
                    context.t("quota.elapsedAt", &[("elapsed", elapsed), ("time", time)])
                } else {
                    elapsed
                }
            }
        },
    };
    (text, pending)
}

/// A per-model window's name as text a terminal draws as it stands and a person can read, cut to `MODEL_WINDOW_NAME_CHARACTERS` characters between the ones a person sees; empty when nothing visible is left.
fn model_window_name(name: &str) -> String {
    leading_graphemes(&visible_display_text(name), MODEL_WINDOW_NAME_CHARACTERS)
        .concat()
        .trim_matches(is_js_space)
        .to_owned()
}

fn provider_windows(summary: &Value, key: &str) -> Vec<QuotaWindow> {
    summary[key]
        .as_array()
        .into_iter()
        .flatten()
        .map(|window| QuotaWindow {
            label: window["measures"].as_str().unwrap_or("").to_owned(),
            fraction: window["utilization"].as_f64(),
            resets_at: window["resetsAt"].as_str().map(str::to_owned),
            period_ms: window["periodMs"].as_f64(),
            weekly: false,
        })
        .collect()
}

/// Every window the quota row can draw, before the thresholds choose among them.
fn candidate_windows(context: &Context<'_>) -> Vec<QuotaWindow> {
    let summary = context.summary;
    if summary["quotaFamilies"]
        .as_array()
        .is_some_and(|families| !families.is_empty())
    {
        return provider_windows(summary, "quotaFamilies");
    }
    let antigravity = context.payload.get("product").and_then(Value::as_str) == Some("antigravity");
    let no_env = BTreeMap::new();
    let (env, model_id) = if antigravity {
        (&no_env, None)
    } else {
        (context.env, context.payload["model"]["id"].as_str())
    };
    let has_provider = summary["provider"].as_str().is_some();
    // A session that selected a provider holds that provider's own windows, so the hide does not reach them: a Bedrock session has no subscription window only when it selected no provider.
    let hidden = !has_provider && hides_subscription_windows(env, model_id);
    let mut unified: Vec<QuotaWindow> = Vec::new();
    let mut model_scoped: Vec<QuotaWindow> = Vec::new();
    if !hidden {
        let label = |custom: &Value, id: &str| {
            custom
                .as_str()
                .filter(|text| !text.is_empty())
                .map_or_else(|| context.t(id, &[]), str::to_owned)
        };
        if let Some(used) = summary["fiveHourUsed"].as_f64() {
            unified.push(QuotaWindow {
                label: label(&context.settings["labels"]["fiveHour"], "quota.fiveHour"),
                fraction: Some(used / FULL_PERCENT),
                resets_at: summary["fiveHourResetAt"].as_str().map(str::to_owned),
                period_ms: Some(FIVE_HOUR_WINDOW_MS),
                weekly: false,
            });
        }
        if let Some(used) = summary["sevenDayUsed"].as_f64() {
            unified.push(QuotaWindow {
                label: label(&context.settings["labels"]["sevenDay"], "quota.sevenDay"),
                fraction: Some(used / FULL_PERCENT),
                resets_at: summary["sevenDayResetAt"].as_str().map(str::to_owned),
                period_ms: Some(SEVEN_DAY_WINDOW_MS),
                weekly: true,
            });
        }
        // The payload's windows describe the account the session is signed in as, which a session that selected a provider does not spend.
        if !has_provider && context.settings["usage"]["modelScoped"].as_bool() == Some(true) {
            model_scoped = context.payload["rate_limits"]["model_scoped"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|window| {
                    let label = model_window_name(window["display_name"].as_str().unwrap_or(""));
                    if label.is_empty() {
                        return None;
                    }
                    let fraction = window["utilization"]
                        .as_f64()
                        .filter(|utilization| utilization.is_finite())
                        .map(|utilization| utilization.clamp(0.0, FULL_PERCENT) / FULL_PERCENT);
                    Some(QuotaWindow {
                        label,
                        fraction,
                        resets_at: window["resets_at"].as_str().map(str::to_owned),
                        period_ms: Some(SEVEN_DAY_WINDOW_MS),
                        weekly: false,
                    })
                })
                .collect();
        }
    }
    let provider = if unified.is_empty() {
        provider_windows(summary, "providerQuotaWindows")
    } else {
        Vec::new()
    };
    unified
        .into_iter()
        .chain(provider)
        .chain(model_scoped)
        .collect()
}

/// The whole percentage a window's fraction stands for, rounded half up whatever representation error the division by 100 left in the fraction.
fn whole_percent_of(fraction: f64) -> f64 {
    js_round(
        to_fixed(fraction * FULL_PERCENT, REPORTED_PERCENT_DIGITS)
            .parse()
            .unwrap_or(0.0),
    )
}

/// The windows to draw: none when no window has used `usage.threshold` yet, and without the weekly window when a five-hour one is drawn beside it and the weekly use is below `usage.sevenDayThreshold`.
fn visible_windows(context: &Context<'_>) -> Vec<QuotaWindow> {
    let candidates = candidate_windows(context);
    let most_used = candidates
        .iter()
        .map(|window| window.fraction.map_or(0.0, whole_percent_of))
        .fold(0.0, f64::max);
    if most_used
        < context.settings["usage"]["threshold"]
            .as_f64()
            .unwrap_or(0.0)
    {
        return Vec::new();
    }
    let summary = context.summary;
    let hides_weekly = match (
        summary["fiveHourUsed"].as_f64(),
        summary["sevenDayUsed"].as_f64(),
    ) {
        (Some(_), Some(seven_day)) => {
            js_round(seven_day)
                < context.settings["usage"]["sevenDayThreshold"]
                    .as_f64()
                    .unwrap_or(0.0)
        }
        _ => false,
    };
    candidates
        .into_iter()
        .filter(|window| !(hides_weekly && window.weekly))
        .collect()
}

/// The quota windows' row: the five-hour and weekly windows, the per-model weekly windows when asked for in a session that selected no provider, every model family's window for an account whose limits are per family, or a provider's own windows when neither the five-hour nor the weekly window is reported.
pub fn quota_row(context: &Context<'_>) -> RowOutput {
    let usage = &context.settings["usage"];
    let style = OwnedBarStyle::of(context, OkRole::Usage);
    let label = |text: &str| context.paint("label", text);
    struct Part {
        label: String,
        fraction: Option<f64>,
        value: String,
        plain_reset: String,
        suffix: String,
    }
    let parts: Vec<Part> = visible_windows(context)
        .into_iter()
        .map(|window| {
            let (reset, _) = format_reset_time(
                context,
                &window,
                usage["resetLabel"].as_bool().unwrap_or(false),
            );
            let plain_reset = if usage["resetLabel"].as_bool() == Some(true) {
                format_reset_time(context, &window, false).0
            } else {
                reset.clone()
            };
            let value = match window.fraction {
                None => NO_FIGURE.to_owned(),
                Some(fraction) => {
                    let clamped = fraction.clamp(0.0, 1.0);
                    let used = fraction * FULL_PERCENT;
                    let shown = if usage["value"].as_str() == Some("remaining") {
                        (FULL_PERCENT - used).max(0.0)
                    } else {
                        used
                    };
                    style.with_style(|bar| {
                        with_color(
                            &status_color(clamped, true, bar),
                            &format!("{}%", written_percent(shown)),
                        )
                    })
                }
            };
            let suffix = if reset.is_empty() {
                String::new()
            } else {
                format!("({reset})")
            };
            Part {
                label: window.label,
                fraction: window.fraction,
                value,
                plain_reset,
                suffix,
            }
        })
        .collect();
    let wrapped = |lines: Vec<String>| {
        RowOutput::Lines(
            pack_lines(&lines, context.width, SEPARATOR)
                .iter()
                .map(|line| line.join(SEPARATOR))
                .collect(),
        )
    };
    if usage["compact"].as_bool() == Some(true) {
        return wrapped(
            parts
                .iter()
                .map(|part| {
                    let compact = paint_core(
                        &context.t("quota.compactLabel", &[("label", part.label.clone())]),
                        &label,
                    );
                    let reset = if part.plain_reset.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", label(&format!("({})", part.plain_reset)))
                    };
                    format!("{compact}{}{reset}", part.value)
                })
                .collect(),
        );
    }
    if usage["bar"].as_bool() != Some(true) {
        return wrapped(
            parts
                .iter()
                .map(|part| {
                    format!(
                        "{}{}{}",
                        label(&format!("{} ", part.label)),
                        part.value,
                        if part.suffix.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", part.suffix)
                        }
                    )
                })
                .collect(),
        );
    }
    RowOutput::Bars(
        parts
            .into_iter()
            .map(|part| {
                let fraction = part.fraction.unwrap_or(0.0).clamp(0.0, 1.0);
                let bar_style = OwnedBarStyle::of(context, OkRole::Usage);
                BarCell {
                    prefix: label(&format!("{} ", part.label)),
                    suffix: format!(
                        " {}{}",
                        part.value,
                        if part.suffix.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", part.suffix)
                        }
                    ),
                    draw: Box::new(move |width| {
                        bar_style.with_style(|bar| draw_bar(fraction, width, bar))
                    }),
                }
            })
            .collect(),
    )
}

/// The directory the session is working in: the client's `cwd`, else its workspace's `current_dir`, which older clients leave out. `None` when the client names neither.
fn working_directory_of(payload: &Value) -> Option<&str> {
    payload["cwd"]
        .as_str()
        .or_else(|| payload["workspace"]["current_dir"].as_str())
        .filter(|cwd| !cwd.is_empty())
}

/// What git must be asked for under the settings: the working tree only when something drawn needs it, the changed files only for the row that lists them, and line counts for the total or for those files.
fn git_query_of(context: &Context<'_>) -> GitQuery {
    let git = &context.settings["git"];
    let files = context.settings["layout"]["rows"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row.as_str() == Some("gitFiles")));
    let line_diff = git["showLineDiff"].as_bool() == Some(true) || files;
    let working_tree = git["showDirty"].as_bool() == Some(true)
        || git["showAheadBehind"].as_bool() == Some(true)
        || files
        || line_diff;
    GitQuery {
        working_tree,
        files,
        line_diff,
    }
}

/// The version control status of the session's working directory under the settings: Jujutsu's when it is enabled and the directory is in a Jujutsu repository (and jj answers), else git's when it is enabled. Never both. Read once for a render.
fn vcs_status_of(context: &Context<'_>) -> Option<VcsStatus> {
    if let Some(read) = context.vcs.borrow().as_ref() {
        return read.clone();
    }
    let status = working_directory_of(context.payload).and_then(|cwd| {
        let jj = if context.settings["jj"]["enabled"].as_bool() == Some(true)
            && is_jj_repository(context.ports, cwd)
        {
            read_jj_status(context.ports, cwd)
        } else {
            None
        };
        jj.or_else(|| {
            if context.settings["git"]["enabled"].as_bool() == Some(true) {
                read_git_status(context.ports, cwd, git_query_of(context))
            } else {
                None
            }
        })
    });
    *context.vcs.borrow_mut() = Some(status.clone());
    status
}

/// The ahead marker's colour: critical from `git.pushCriticalAt`, warning from `git.pushWarnAt`, else the branch's own; a threshold of 0 is off.
fn ahead_text(context: &Context<'_>, ahead: f64) -> String {
    let text = format!("\u{2191}{}", to_fixed(ahead, 0));
    let critical = context.settings["git"]["pushCriticalAt"]
        .as_f64()
        .unwrap_or(0.0);
    let warn = context.settings["git"]["pushWarnAt"]
        .as_f64()
        .unwrap_or(0.0);
    if critical > 0.0 && ahead >= critical {
        return context.paint("critical", &text);
    }
    context.paint(
        if warn > 0.0 && ahead >= warn {
            "warning"
        } else {
            "gitBranch"
        },
        &text,
    )
}

/// The working directory's version control: `git:(main* \u{2191}2 \u{2193}1 [+10 -3])`, or `jj:(bookmark* !conflict)` in a Jujutsu repository. Each marker is drawn only when its setting asks for it, and ahead, behind and line counts are git's alone.
pub fn vcs_segment(context: &Context<'_>) -> Option<String> {
    let status = vcs_status_of(context)?;
    let is_git = status.kind == VcsKind::Git;
    let settings = &context.settings[status.kind.name()];
    let show_dirty = settings["showDirty"].as_bool() == Some(true);
    let name = if status.detached {
        context.t("vcs.detached", &[("commit", status.branch.clone())])
    } else {
        status.branch.clone()
    };
    let mut inner = vec![context.paint(
        "gitBranch",
        &format!(
            "{name}{}",
            if show_dirty && status.dirty { "*" } else { "" }
        ),
    )];
    if is_git && settings["showAheadBehind"].as_bool() == Some(true) {
        if status.ahead > 0.0 {
            inner.push(ahead_text(context, status.ahead));
        }
        if status.behind > 0.0 {
            inner.push(context.paint(
                "gitBranch",
                &format!("\u{2193}{}", to_fixed(status.behind, 0)),
            ));
        }
    }
    if is_git
        && settings["showLineDiff"].as_bool() == Some(true)
        && let Some(lines) = status.line_diff
    {
        let mut counts = Vec::new();
        if lines.added > 0.0 {
            counts.push(context.paint("context", &format!("+{}", to_fixed(lines.added, 0))));
        }
        if lines.deleted > 0.0 {
            counts.push(context.paint("critical", &format!("-{}", to_fixed(lines.deleted, 0))));
        }
        if !counts.is_empty() {
            inner.push(format!("[{}]", counts.join(" ")));
        }
    }
    if !is_git && settings["showConflicts"].as_bool() == Some(true) && status.conflict {
        inner.push(context.paint("critical", &context.t("vcs.conflict", &[])));
    }
    Some(format!(
        "{}:({}{}",
        status.kind.name(),
        inner.join(" "),
        context.paint("git", ")")
    ))
}

/// The most changed files named: the line is one line, and the files changed last are the ones a person is working on, so the rest are counted.
const MAX_FILES_SHOWN: usize = 6;
/// The narrowest terminal that draws the line: below it most entries would be cut off by the client, so the row draws nothing rather than a stub.
const MIN_COLUMNS: usize = 60;

/// The git working tree's changed files on one line: up to six tracked files, the most recently modified first, each marked `+` added, `~` modified or `-` deleted with its own lines changed when counted, then how many more there are and how many files are untracked. Draws nothing in a Jujutsu repository, outside a repository, or on a terminal narrower than the line needs.
pub fn git_files_row(context: &Context<'_>) -> RowOutput {
    let none = RowOutput::Lines(Vec::new());
    if context.terminal_width < MIN_COLUMNS {
        return none;
    }
    let Some(files) = vcs_status_of(context).and_then(|status| status.files) else {
        return none;
    };
    if files.tracked.is_empty() && files.untracked == 0 {
        return none;
    }
    let shown = &files.tracked[..files.tracked.len().min(MAX_FILES_SHOWN)];
    let mut entries: Vec<String> = shown
        .iter()
        .map(|file| {
            let (mark, role) = match file.kind {
                ChangeKind::Added => ("+", "context"),
                ChangeKind::Deleted => ("-", "critical"),
                ChangeKind::Modified => ("~", "warning"),
            };
            let counts: Vec<String> = file
                .lines
                .map(|lines| {
                    let mut counts = Vec::new();
                    if lines.added > 0.0 {
                        counts.push(
                            context.paint("context", &format!("+{}", to_fixed(lines.added, 0))),
                        );
                    }
                    if lines.deleted > 0.0 {
                        counts.push(
                            context.paint("critical", &format!("-{}", to_fixed(lines.deleted, 0))),
                        );
                    }
                    counts
                })
                .unwrap_or_default();
            let diff = if counts.is_empty() {
                String::new()
            } else {
                format!(
                    "{}{}{}",
                    context.paint("label", "("),
                    counts.join(" "),
                    context.paint("label", ")")
                )
            };
            format!(
                "{}{}{diff}",
                context.paint(role, mark),
                context.paint(role, &file.basename)
            )
        })
        .collect();
    let overflow = files.tracked.len() - shown.len();
    if overflow > 0 {
        entries.push(context.paint(
            "label",
            &context.t("more", &[("count", overflow.to_string())]),
        ));
    }
    if files.untracked > 0 {
        entries.push(context.paint("label", &format!("?{}", files.untracked)));
    }
    RowOutput::Lines(vec![entries.join("  ")])
}

/// What a command's output holds as its label: a JSON object whose `label` is the text to draw, else the first line that shows something.
fn label_of(output: &str) -> String {
    let stripped = crate::sanitise::strip_escape_sequences(output);
    let text = stripped.strip_prefix('\u{feff}').unwrap_or(&stripped);
    if let Ok(parsed) = serde_json::from_str::<Value>(text)
        && let Some(label) = parsed
            .as_object()
            .and_then(|object| object.get("label"))
            .and_then(Value::as_str)
    {
        return bounded_visible_words(label);
    }
    for line in text.split('\n') {
        let label = if could_show_something(line) {
            bounded_visible_words(line)
        } else {
            String::new()
        };
        if !label.is_empty() {
            return label;
        }
    }
    String::new()
}

/// The output of the command `extra.command` names, as a header segment; `None` when no command is set, or when it fails, outruns the ports' time limit, writes output as large as the size limit or larger, or prints nothing visible. No shell reads the command: the first entry is the program and the rest its arguments.
pub fn extra_segment(context: &Context<'_>) -> Option<String> {
    let command: Vec<&str> = context.settings["extra"]["command"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let (program, args) = command.split_first()?;
    let home = context.ports.home_directory();
    let cwd = working_directory_of_payload(context.payload).map_or(home, str::to_owned);
    let label = label_of(&context.ports.run_in_file(program, args, &cwd)?);
    if label.is_empty() { None } else { Some(label) }
}

/// The client's `cwd`, else its workspace's `current_dir`: unlike the working directory the version control reads, an empty name stands.
fn working_directory_of_payload(payload: &Value) -> Option<&str> {
    payload["cwd"]
        .as_str()
        .or_else(|| payload["workspace"]["current_dir"].as_str())
}

/// The line of the person's own text (`customLine.text`) in the custom colour, cut to the usable width; `None` when the text is empty or has nothing visible in it.
pub fn custom_line(context: &Context<'_>) -> Option<String> {
    let text = visible_display_text(
        context.settings["customLine"]["text"]
            .as_str()
            .unwrap_or(""),
    );
    if text.is_empty() {
        return None;
    }
    Some(context.paint("custom", &truncate_to_columns(&text, context.width)))
}

/// The count of one kind of configuration item in words, or `None` at zero. The language has one message for a count of one and another for any other number.
fn counted(context: &Context<'_>, count: usize, id: &str) -> Option<String> {
    if count == 0 {
        return None;
    }
    let form = if count == 1 { "one" } else { "other" };
    Some(context.t(&format!("{id}.{form}"), &[("count", count.to_string())]))
}

/// What the session's configuration holds, as a line of counts (`2 CLAUDE.md | 14 rules | 3 MCPs | 5 hooks`, each left out at zero, broken onto further lines when the width needs it); drawn only when the total reaches `environment.threshold`, and never when there is nothing to count.
pub fn environment_row(context: &Context<'_>) -> RowOutput {
    let project = working_directory_of_payload(context.payload);
    let counts = count_configuration(context.ports, context.env, project);
    let total = counts.claude_md + counts.rules + counts.mcp_servers + counts.hook_events;
    let threshold = context.settings["environment"]["threshold"]
        .as_f64()
        .unwrap_or(0.0);
    if total == 0 || (total as f64) < threshold {
        return RowOutput::Lines(Vec::new());
    }
    let parts: Vec<String> = [
        counted(context, counts.claude_md, "environment.claudeMd"),
        counted(context, counts.rules, "environment.rules"),
        counted(context, counts.mcp_servers, "environment.mcp"),
        counted(context, counts.hook_events, "environment.hooks"),
    ]
    .into_iter()
    .flatten()
    .map(|part| context.paint("label", &part))
    .collect();
    RowOutput::Lines(
        pack_lines(&parts, context.width, SEPARATOR)
            .iter()
            .map(|line| line.join(SEPARATOR))
            .collect(),
    )
}

/// The output style a settings file names, or `None` when the file is missing, is not JSON, or names none.
fn output_style_in(ports: &dyn Ports, file: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(&ports.read_text(file)?).ok()?;
    let style = bounded_display_text(
        parsed
            .as_object()?
            .get("outputStyle")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    if style.is_empty() { None } else { Some(style) }
}

/// The output style the session's settings choose, or `None` when none does. The settings layers are read in the order the client applies them, each overriding the last: the user's settings, the user's local settings, the project's, and the project's local ones.
pub fn output_style_segment(context: &Context<'_>) -> Option<String> {
    // An empty `CLAUDE_CONFIG_DIR` is unset, as the launcher reads it: taken literally it would put the settings files in the working directory.
    let configuration = context
        .env
        .get("CLAUDE_CONFIG_DIR")
        .filter(|pinned| !pinned.is_empty())
        .cloned()
        .unwrap_or_else(|| join_path(&context.ports.home_directory(), ".claude"));
    let mut files = vec![
        join_path(&configuration, "settings.json"),
        join_path(&configuration, "settings.local.json"),
    ];
    if let Some(project) = working_directory_of_payload(context.payload) {
        files.push(join_path(&join_path(project, ".claude"), "settings.json"));
        files.push(join_path(
            &join_path(project, ".claude"),
            "settings.local.json",
        ));
    }
    let style = files
        .iter()
        .rev()
        .find_map(|file| output_style_in(context.ports, file))?;
    Some(context.t("outputStyle.name", &[("name", style)]))
}

/// Today's spend across the sessions seen on this machine, as `Today $12.34`; `None` until a session has been seen. Drawing it records this session's cost in the day's ledger through the state port, which is how the sessions' spends reach one another.
pub fn daily_cost_segment(context: &Context<'_>) -> Option<String> {
    let cost = resolve_session_cost(context).map(|cost| DailyCost {
        usd: cost.usd,
        source: if cost.native {
            CostSource::Native
        } else {
            CostSource::Estimate
        },
    });
    let today = context.ports.local_day(context.now_ms);
    let spend = record_daily_spend(
        context.ports,
        context.now_ms,
        &today,
        context.payload["session_id"].as_str(),
        cost,
    )?;
    Some(context.t("cost.today", &[("amount", format_usd(spend))]))
}

/// How fast the model is writing, in output tokens a second, measured between this refresh and the previous one of the session (the previous sample is kept through the ports), so it shows only while a response is streaming. The count of the latest request's output tokens comes from the context window frame drawn, and a client that reports none has the transcript's growth stand in for it.
pub fn speed_segment(context: &Context<'_>) -> Option<String> {
    let transcript_path = context.payload["transcript_path"].as_str()?;
    let key = crate::context_frame::transcript_key_of(context.ports, transcript_path)?;
    let output_tokens = drawn_context_frame(context)
        .and_then(|frame| frame.get("current_usage")?.get("output_tokens")?.as_f64());
    // The size is read at the trimmed path as sent and not at the key, which is cleaned as text.
    let transcript_bytes = if output_tokens.is_none() {
        context
            .ports
            .file_size(transcript_path.trim_matches(is_js_space))
            .map(|bytes| bytes as f64)
    } else {
        None
    };
    let rate = crate::speed::track_speed(
        context.ports,
        &key,
        crate::speed::SpeedSample {
            at: context.now_ms,
            output_tokens,
            transcript_bytes,
        },
    )?;
    Some(context.t("speed.rate", &[("rate", to_fixed(rate, 1))]))
}

/// Whether the context frame the elements draw from will ask for the transcript's newest compaction: only when the payload's own frame is a suspicious zero whose percentage the row would not draw, and the payload names a transcript the frame record can be kept by.
pub fn compaction_wanted(context: &Context<'_>) -> bool {
    let Some(frame) = context.payload.get("context_window") else {
        return false;
    };
    if crate::context_frame::transcript_key_of(
        context.ports,
        context.payload["transcript_path"].as_str().unwrap_or(""),
    )
    .is_none()
        || context.payload["transcript_path"].as_str().is_none()
    {
        return false;
    }
    let payload_view = view_of(context.payload);
    let draws_percent = context_used_percent(context, &payload_view).is_some_and(|percent| {
        written_percent(percent)
            .parse::<f64>()
            .is_ok_and(|written| written > 0.0)
    });
    crate::context_frame::is_suspicious_zero(frame) && !draws_percent
}

/// `text` in the colour of `role`, as the settings paint it.
pub fn paint_role(context: &Context<'_>, role: &str, text: &str) -> String {
    context.paint(role, text)
}
