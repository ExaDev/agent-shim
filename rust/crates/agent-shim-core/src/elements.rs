//! The statusline's header segments: each draws one fact about the session as text, or nothing.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::colour::ColourSetting;
use crate::cost::format_usd;
use crate::messages::translate;
use crate::palette::Palette;
use crate::platform::is_bedrock_model_id;
use crate::project_path::{PathLevels, added_dir_names, format_project_path};
use crate::sanitise::bounded_display_text;

/// Everything a segment needs to draw itself.
pub struct Context<'a> {
    /// What the front door knows about the session.
    pub summary: &'a Value,
    /// The client's payload, read into the fields the statusline uses.
    pub payload: &'a Value,
    /// The settings, resolved.
    pub settings: &'a Value,
    pub colour_enabled: bool,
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
