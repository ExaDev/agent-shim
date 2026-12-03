//! Which cloud platform or plan a session runs on, as claude-hud labels it, from the environment and the model id.

use std::collections::BTreeMap;

/// The labels drawn beside the model name, each under the condition `model_platform_of` states.
#[derive(Debug, PartialEq, Eq)]
pub enum ModelPlatform {
    Bedrock,
    Vertex,
    MiniMax,
    Enterprise,
}

impl ModelPlatform {
    /// The label as it is drawn: a product's name, which no language translates.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Bedrock => "Bedrock",
            Self::Vertex => "Vertex",
            Self::MiniMax => "MiniMax",
            Self::Enterprise => "Enterprise",
        }
    }
}

/// The environment variables of a session, by name.
pub type Env = BTreeMap<String, String>;

const SWITCH_ON: &str = "1";
const MINIMAX_ENDPOINTS: [&str; 2] = [
    "https://api.minimax.io/anthropic",
    "https://api.minimaxi.com/anthropic",
];
const ENTERPRISE_MODEL_IDS: [&str; 3] = ["opusplan", "sonnetplan", "haikuplan"];
const BEDROCK_MODEL_ID_MARK: &str = "anthropic.claude-";

/// The origin and path of an `https` URL the way `URL` reports them (host in lower case, the default port dropped), or `None` for anything else, which no endpoint in the list can be.
fn origin_and_path(base: &str) -> Option<String> {
    let rest = base
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("https://"))
        .map(|_| &base[8..])?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_and_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, tail)| tail);
    let (host, port) = match host_and_port.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || host_and_port.starts_with('[') => {
            (host, Some(port))
        }
        _ => (host_and_port, None),
    };
    if port.is_some_and(|port| !port.is_empty() && port != "443") || host.is_empty() {
        return None;
    }
    let path_and_more = &rest[authority_end..];
    let path_end = path_and_more
        .find(['?', '#'])
        .unwrap_or(path_and_more.len());
    let path = if path_end == 0 {
        "/"
    } else {
        &path_and_more[..path_end]
    };
    Some(format!(
        "https://{}{}",
        host.to_ascii_lowercase(),
        path.trim_end_matches('/')
    ))
}

/// Whether the session's Anthropic base URL (`ANTHROPIC_BASE_URL`, else `ANTHROPIC_API_BASE_URL`, each trimmed and ignored when empty) is one of the MiniMax endpoints.
fn is_minimax_endpoint(env: &Env) -> bool {
    let base = ["ANTHROPIC_BASE_URL", "ANTHROPIC_API_BASE_URL"]
        .iter()
        .filter_map(|name| env.get(*name))
        .map(|value| value.trim())
        .find(|value| !value.is_empty());
    base.and_then(origin_and_path)
        .is_some_and(|normal| MINIMAX_ENDPOINTS.contains(&normal.as_str()))
}

/// The label drawn beside the model name, or `None` when none applies: Bedrock, Vertex, MiniMax or Enterprise, in that order of precedence.
pub fn model_platform_of(env: &Env, model_id: Option<&str>) -> Option<ModelPlatform> {
    if env
        .get("CLAUDE_CODE_USE_BEDROCK")
        .is_some_and(|value| value == SWITCH_ON)
    {
        return Some(ModelPlatform::Bedrock);
    }
    if env
        .get("CLAUDE_CODE_USE_VERTEX")
        .is_some_and(|value| value == SWITCH_ON)
    {
        return Some(ModelPlatform::Vertex);
    }
    if is_minimax_endpoint(env) {
        return Some(ModelPlatform::MiniMax);
    }
    model_id
        .is_some_and(|id| ENTERPRISE_MODEL_IDS.contains(&id.to_lowercase().as_str()))
        .then_some(ModelPlatform::Enterprise)
}

/// Whether a model id is a Bedrock one: it contains `anthropic.claude-` in any case.
pub fn is_bedrock_model_id(model_id: Option<&str>) -> bool {
    model_id.is_some_and(|id| id.to_lowercase().contains(BEDROCK_MODEL_ID_MARK))
}

/// Whether the subscription windows do not apply to the session.
pub fn hides_subscription_windows(env: &Env, model_id: Option<&str>) -> bool {
    model_platform_of(env, model_id) == Some(ModelPlatform::Bedrock)
        || is_bedrock_model_id(model_id)
}
