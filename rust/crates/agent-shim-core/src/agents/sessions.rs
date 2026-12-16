//! Cross-identity session discovery, deduplicated by real `projects/` directory path.

use std::fmt;
use std::path::PathBuf;

use super::read::{
    AgentFs, SessionAgentTree, SessionRef, SessionSummary, cmp_utf16, list_session_refs,
    read_session_agent_tree, summarise_session,
};

/// Pair mapping an identity name to its isolated configuration directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityStoreInput {
    pub name: String,
    pub config_dir: PathBuf,
}

/// Deduplicated history store shared by one or more identities whose `projects/` resolves to the same path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryStore {
    pub config_dir: PathBuf,
    pub identities: Vec<String>,
}

/// Session resolved across deduplicated identity stores.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocatedSession {
    pub identities: Vec<String>,
    pub config_dir: PathBuf,
    pub reference: SessionRef,
}

/// Resolved session view pairing exposing identities with the full agent tree.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionView {
    pub identities: Vec<String>,
    pub tree: SessionAgentTree,
}

/// Error raised when a session or identity filter fails to resolve cleanly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionLookupError {
    pub message: String,
}

impl fmt::Display for SessionLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SessionLookupError {}

/// Groups identities sharing the same real `projects/` directory path, in input order.
/// Identities without an existing/resolvable `projects/` directory are omitted.
#[must_use]
pub fn history_stores(fs: &dyn AgentFs, identities: &[IdentityStoreInput]) -> Vec<HistoryStore> {
    let mut stores: Vec<(PathBuf, HistoryStore)> = Vec::new();
    for entry in identities {
        let Some(real_projects) = fs.realpath(&entry.config_dir.join("projects")) else {
            continue;
        };
        if let Some((_, existing)) = stores.iter_mut().find(|(real, _)| *real == real_projects) {
            existing.identities.push(entry.name.clone());
        } else {
            stores.push((
                real_projects,
                HistoryStore {
                    config_dir: entry.config_dir.clone(),
                    identities: vec![entry.name.clone()],
                },
            ));
        }
    }
    stores.into_iter().map(|(_, store)| store).collect()
}

/// Collects sessions across identities, excluding empty sessions unless `include_all` is true.
///
/// # Errors
///
/// Returns [`SessionLookupError`] if `filter_identity` names no configured identity.
pub fn collect_session_list(
    fs: &dyn AgentFs,
    identities: &[IdentityStoreInput],
    filter_identity: Option<&str>,
    include_all: bool,
) -> Result<Vec<SessionSummary>, SessionLookupError> {
    let filtered: Vec<IdentityStoreInput> = match filter_identity {
        None => identities.to_vec(),
        Some(wanted) => {
            let kept: Vec<IdentityStoreInput> = identities
                .iter()
                .filter(|id| id.name == wanted)
                .cloned()
                .collect();
            if kept.is_empty() {
                return Err(SessionLookupError {
                    message: format!("no identity named \"{wanted}\""),
                });
            }
            kept
        }
    };

    let mut sessions = Vec::new();
    for store in history_stores(fs, &filtered) {
        for r in list_session_refs(fs, &store.config_dir) {
            let summary = summarise_session(
                fs,
                &store.config_dir,
                &r.project,
                &r.entry,
                store.identities.clone(),
            );
            if include_all || summary.agent_count > 0 || summary.workflow_run_count > 0 {
                sessions.push(summary);
            }
        }
    }

    sessions.sort_by(|left, right| {
        let left_at = left.updated_at.as_deref().unwrap_or("");
        let right_at = right.updated_at.as_deref().unwrap_or("");
        cmp_utf16(right_at, left_at).then_with(|| cmp_utf16(&left.session_id, &right.session_id))
    });
    Ok(sessions)
}

/// Resolves a session ID or unambiguous prefix from pre-collected [`SessionSummary`] items.
///
/// # Errors
///
/// Returns [`SessionLookupError`] when zero or multiple distinct sessions match `query`.
pub fn locate_session(
    sessions: &[SessionSummary],
    query: &str,
) -> Result<SessionSummary, SessionLookupError> {
    let matches: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|s| s.session_id.starts_with(query))
        .collect();
    let exact: Vec<&SessionSummary> = matches
        .iter()
        .copied()
        .filter(|s| s.session_id == query)
        .collect();
    let candidates = if exact.is_empty() { &matches } else { &exact };
    if candidates.len() == 1 {
        return Ok(candidates[0].clone());
    }
    if candidates.is_empty() {
        return Err(SessionLookupError {
            message: format!("no session matches \"{query}\""),
        });
    }
    let described: Vec<String> = candidates
        .iter()
        .map(|s| format!("{} ({})", s.session_id, s.identities.join(", ")))
        .collect();
    Err(SessionLookupError {
        message: format!(
            "\"{query}\" matches {} sessions: {}; give more of the id or pass --identity",
            candidates.len(),
            described.join("; ")
        ),
    })
}

/// Resolves a session ID or prefix directly from identity stores (including empty sessions).
///
/// # Errors
///
/// Returns [`SessionLookupError`] if `only_identity` is unknown or zero/multiple sessions match.
pub fn locate_session_in_stores(
    fs: &dyn AgentFs,
    identities: &[IdentityStoreInput],
    query: &str,
    only_identity: Option<&str>,
) -> Result<LocatedSession, SessionLookupError> {
    let filtered: Vec<IdentityStoreInput> = match only_identity {
        None => identities.to_vec(),
        Some(wanted) => {
            let kept: Vec<IdentityStoreInput> = identities
                .iter()
                .filter(|id| id.name == wanted)
                .cloned()
                .collect();
            if kept.is_empty() {
                return Err(SessionLookupError {
                    message: format!("no identity named \"{wanted}\""),
                });
            }
            kept
        }
    };

    let mut matches = Vec::new();
    for store in history_stores(fs, &filtered) {
        for reference in list_session_refs(fs, &store.config_dir) {
            if reference.session_id.starts_with(query) {
                matches.push(LocatedSession {
                    identities: store.identities.clone(),
                    config_dir: store.config_dir.clone(),
                    reference,
                });
            }
        }
    }
    let exact: Vec<&LocatedSession> = matches
        .iter()
        .filter(|m| m.reference.session_id == query)
        .collect();
    let candidates: Vec<&LocatedSession> = if exact.is_empty() {
        matches.iter().collect()
    } else {
        exact
    };
    if candidates.len() == 1 {
        return Ok(candidates[0].clone());
    }
    if candidates.is_empty() {
        return Err(SessionLookupError {
            message: format!("no session matches \"{query}\""),
        });
    }
    let described: Vec<String> = candidates
        .iter()
        .map(|m| format!("{} ({})", m.reference.session_id, m.identities.join(", ")))
        .collect();
    Err(SessionLookupError {
        message: format!(
            "\"{query}\" matches {} sessions: {}; give more of the id or pass --identity",
            candidates.len(),
            described.join("; ")
        ),
    })
}

/// Resolves a session ID or prefix across identities and reads its complete agent tree.
///
/// # Errors
///
/// Returns [`SessionLookupError`] if the identity filter or session query cannot resolve cleanly.
pub fn show_session(
    fs: &dyn AgentFs,
    identities: &[IdentityStoreInput],
    query: &str,
    only_identity: Option<&str>,
    extra_task_list_ids: &[String],
) -> Result<SessionView, SessionLookupError> {
    let located = locate_session_in_stores(fs, identities, query, only_identity)?;
    let tree = read_session_agent_tree(
        fs,
        &located.config_dir,
        &located.reference.project,
        &located.reference.entry,
        extra_task_list_ids,
    );
    Ok(SessionView {
        identities: located.identities,
        tree,
    })
}
