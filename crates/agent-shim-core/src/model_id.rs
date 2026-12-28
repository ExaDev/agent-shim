//! Claude model ids.

/// The parts of a Claude model id a person names it by.
#[derive(Debug, PartialEq, Eq)]
pub struct ClaudeModel {
    /// The family in lower case: `opus`, `sonnet` or `haiku`.
    pub family: String,
    /// The version as `4.7`, `4` or `3.5`; `None` for a bare family alias.
    pub version: Option<String>,
}

fn is_version_part(token: &str) -> bool {
    (1..=2).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_date(token: &str) -> bool {
    token.len() == 8 && token.bytes().all(|byte| byte.is_ascii_digit())
}

/// The family and version of a Claude model id in either naming, family first (`claude-opus-4-7`, `claude-sonnet-4-20250514`) or version first (`claude-3-5-sonnet-20241022`), or `None` for an id that is not one.
pub fn parse_claude_model_id(id: &str) -> Option<ClaudeModel> {
    let lower = id.to_lowercase();
    let body = lower.strip_prefix("claude-").unwrap_or(&lower);
    let tokens: Vec<&str> = body.split('-').collect();
    let family_at = tokens
        .iter()
        .position(|token| matches!(*token, "opus" | "sonnet" | "haiku"))?;
    let leading = &tokens[..family_at];
    if leading.len() > 2 || !leading.iter().all(|token| is_version_part(token)) {
        return None;
    }
    let mut trailing = &tokens[family_at + 1..];
    if let Some((last, rest)) = trailing.split_last()
        && is_date(last)
    {
        trailing = rest;
    }
    if trailing.len() > 2 || !trailing.iter().all(|token| is_version_part(token)) {
        return None;
    }
    let (major, minor) = if let Some(first) = leading.first() {
        (Some(*first), leading.get(1).copied())
    } else {
        (trailing.first().copied(), trailing.get(1).copied())
    };
    let version = major
        .map(|major| minor.map_or_else(|| major.to_owned(), |minor| format!("{major}.{minor}")));
    Some(ClaudeModel {
        family: tokens[family_at].to_owned(),
        version,
    })
}
