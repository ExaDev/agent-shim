//! Reconciling a farm with the canonical `~/.claude` before it is rebuilt: what Claude Code wrote into the farm is adopted back, and nothing it wrote is discarded.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::types::{Diagnostic, Severity};

/// What lies at a path of a listing, and its content hash when it is a file and has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListingEntry {
    pub rel: String,
    pub kind: ListingKind,
    pub content_hash: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListingKind {
    Directory,
    File,
    Symlink,
}

impl ListingEntry {
    /// An entry from the JSON a case gives, or None when it names no path or kind.
    pub fn from_json(value: &Value) -> Option<Self> {
        let kind = match value.get("kind")?.as_str()? {
            "dir" => ListingKind::Directory,
            "file" => ListingKind::File,
            "symlink" => ListingKind::Symlink,
            _ => return None,
        };
        Some(Self {
            rel: value.get("rel")?.as_str()?.to_owned(),
            kind,
            content_hash: value
                .get("contentHash")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// What the reconciliation does with one path of the farm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileAction {
    /// The farm's copy is adopted into the canonical tree.
    Adopt {
        rel: String,
    },
    /// Both have the path with different content; the farm's copy is kept beside the canonical one.
    AdoptConflict {
        rel: String,
    },
    Skip {
        rel: String,
        reason: SkipReason,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    IsSymlink,
    TrackedMaterialisedDir,
    IdenticalContent,
}

impl ReconcileAction {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Adopt { .. } => "adopt",
            Self::AdoptConflict { .. } => "adopt-conflict",
            Self::Skip { .. } => "skip",
        }
    }

    pub fn rel(&self) -> &str {
        match self {
            Self::Adopt { rel } | Self::AdoptConflict { rel } | Self::Skip { rel, .. } => rel,
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Adopt { rel } => {
                json!({ "kind": "adopt", "rel": rel, "reason": "absent-from-canonical" })
            }
            Self::AdoptConflict { rel } => json!({ "kind": "adopt-conflict", "rel": rel }),
            Self::Skip { rel, reason } => json!({
                "kind": "skip",
                "rel": rel,
                "reason": match reason {
                    SkipReason::IsSymlink => "is-symlink",
                    SkipReason::TrackedMaterialisedDir => "tracked-materialised-dir",
                    SkipReason::IdenticalContent => "identical-content",
                },
            }),
        }
    }
}

/// The plan: what to do with each path, what to report, and whether the manifest was missing so every directory was treated as built by the farm.
pub struct ReconciliationPlan {
    pub actions: Vec<ReconcileAction>,
    pub diagnostics: Vec<Diagnostic>,
    pub conservative: bool,
}

impl ReconciliationPlan {
    pub fn to_json(&self) -> Value {
        json!({
            "actions": self.actions.iter().map(ReconcileAction::to_json).collect::<Vec<_>>(),
            "diagnostics": self.diagnostics.iter().map(Diagnostic::to_json).collect::<Vec<_>>(),
            "conservative": self.conservative,
        })
    }
}

fn parent_of(rel: &str) -> &str {
    rel.rfind('/').map_or("", |at| &rel[..at])
}

fn index_by_parent(listing: &[ListingEntry]) -> BTreeMap<&str, Vec<&ListingEntry>> {
    let mut children: BTreeMap<&str, Vec<&ListingEntry>> = BTreeMap::new();
    for entry in listing {
        children
            .entry(parent_of(&entry.rel))
            .or_default()
            .push(entry);
    }
    for bucket in children.values_mut() {
        bucket.sort_by(|a, b| a.rel.encode_utf16().cmp(b.rel.encode_utf16()));
    }
    children
}

struct Pass<'a> {
    farm_children: BTreeMap<&'a str, Vec<&'a ListingEntry>>,
    canonical: BTreeMap<&'a str, &'a ListingEntry>,
    materialised: BTreeSet<String>,
    actions: Vec<ReconcileAction>,
    diagnostics: Vec<Diagnostic>,
}

impl Pass<'_> {
    fn visit(&mut self, dir: &str) {
        let children: Vec<&ListingEntry> = self.farm_children.get(dir).cloned().unwrap_or_default();
        for child in children {
            let rel = child.rel.clone();
            if child.kind == ListingKind::Symlink {
                self.actions.push(ReconcileAction::Skip {
                    rel,
                    reason: SkipReason::IsSymlink,
                });
                continue;
            }
            if child.kind == ListingKind::Directory && self.materialised.contains(&rel) {
                self.actions.push(ReconcileAction::Skip {
                    rel: rel.clone(),
                    reason: SkipReason::TrackedMaterialisedDir,
                });
                self.visit(&rel);
                continue;
            }
            if child.kind == ListingKind::Directory {
                if self
                    .farm_children
                    .get(rel.as_str())
                    .is_none_or(Vec::is_empty)
                {
                    if self.canonical.contains_key(rel.as_str()) {
                        self.actions.push(ReconcileAction::Skip {
                            rel,
                            reason: SkipReason::IdenticalContent,
                        });
                    } else {
                        self.actions.push(ReconcileAction::Adopt { rel });
                    }
                    continue;
                }
                // A real directory Claude Code created: its existence is implied by its contents, so descending emits one action per leaf, which keeps the pass idempotent.
                self.visit(&rel);
                continue;
            }
            match self.canonical.get(rel.as_str()) {
                None => self.actions.push(ReconcileAction::Adopt { rel }),
                Some(held)
                    if held.content_hash.is_some() && held.content_hash == child.content_hash =>
                {
                    self.actions.push(ReconcileAction::Skip {
                        rel,
                        reason: SkipReason::IdenticalContent,
                    })
                }
                Some(_) => {
                    self.diagnostics.push(Diagnostic {
                        code: "RECONCILE_CONFLICT",
                        severity: Severity::Warning,
                        message: format!("\"{rel}\" exists both in the farm and in the canonical ~/.claude with different content. The canonical copy is left authoritative and the farm's copy is preserved alongside it rather than either being discarded."),
                        subject: Some(rel.clone()),
                        layer: None,
                    });
                    self.actions.push(ReconcileAction::AdoptConflict { rel });
                }
            }
        }
    }
}

/// Plans what to adopt from the farm. `manifest_materialised` is the directories the previous farm recorded building, or None when its manifest is missing, in which case every real directory of the farm counts as built by it, which over-adopts rather than risking what Claude Code wrote.
pub fn plan_reconciliation(
    manifest_materialised: Option<&[String]>,
    farm_listing: &[ListingEntry],
    canonical_listing: &[ListingEntry],
) -> ReconciliationPlan {
    let conservative = manifest_materialised.is_none();
    let mut diagnostics = Vec::new();
    let mut materialised: BTreeSet<String> = BTreeSet::from([String::new()]);
    match manifest_materialised {
        Some(recorded) => materialised.extend(recorded.iter().cloned()),
        None => {
            materialised.extend(
                farm_listing
                    .iter()
                    .filter(|entry| entry.kind == ListingKind::Directory)
                    .map(|entry| entry.rel.clone()),
            );
            diagnostics.push(Diagnostic {
                code: "FARM_MANIFEST_MISSING",
                severity: Severity::Warning,
                message: "The previous farm's manifest is missing or unreadable, so there is no record of which directories the farm built itself. Every real directory in the farm was treated as materialised and every real child examined for adoption. This over-adopts rather than risking data Claude Code wrote being discarded.".to_owned(),
                subject: None,
                layer: None,
            });
        }
    }
    let mut pass = Pass {
        farm_children: index_by_parent(farm_listing),
        canonical: canonical_listing
            .iter()
            .map(|entry| (entry.rel.as_str(), entry))
            .collect(),
        materialised,
        actions: Vec::new(),
        diagnostics,
    };
    pass.visit("");
    ReconciliationPlan {
        actions: pass.actions,
        diagnostics: pass.diagnostics,
        conservative,
    }
}
