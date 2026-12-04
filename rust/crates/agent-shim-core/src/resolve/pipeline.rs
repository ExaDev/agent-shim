//! The whole resolution for one launch, in one call: assemble the layers, fold them, classify the real entries, decide each, and plan the farm.

use serde_json::{Value, json};

use super::decide::{Decision, EntryFacts, resolve_all, top_level_names};
use super::flatten::{Flattened, flatten_layers};
use super::plan::{FarmPlan, plan_farm};
use super::types::{Diagnostic, Severity};
use super::walk::{AssembledCascade, CascadeInput, assemble_cascade};
use crate::classify::{Classification, classify_entries};
use crate::statusline_settings::SettingsError;

/// Everything one launch needs resolved.
pub struct ResolveDecisionsInput<'a> {
    pub facts: &'a EntryFacts,
    pub claude_home: &'a str,
    pub cascade: &'a CascadeInput<'a>,
    /// The category map the entries are classified against, and a local overlay.
    pub defaults: &'a Value,
    pub overlay: Option<&'a Value>,
}

/// The fully resolved state of one launch.
pub struct ResolvedState {
    pub assembled: AssembledCascade,
    pub flattened: Flattened,
    pub classification: Classification,
    pub decisions: Vec<(String, Decision)>,
    pub farm: FarmPlan,
    pub diagnostics: Vec<Diagnostic>,
}

impl ResolvedState {
    /// The state as a corpus case records it.
    pub fn to_json(&self) -> Value {
        let mut assembled = json!({
            "layers": self.assembled.layers.iter().map(super::types::Layer::to_json).collect::<Vec<_>>(),
            "diagnostics": self.assembled.diagnostics.iter().map(Diagnostic::to_json).collect::<Vec<_>>(),
        });
        if let Some(pin) = &self.assembled.identity_pin {
            assembled["identityPin"] = json!(pin);
        }
        if let Some(profile) = &self.assembled.directory_config_profile {
            assembled["directoryConfigProfile"] = json!(profile);
        }
        json!({
            "assembled": assembled,
            "flattened": self.flattened.to_json(),
            "decisions": self.decisions.iter().map(|(rel, decision)| json!([rel, decision.to_json(&self.flattened)])).collect::<Vec<_>>(),
            "farm": self.farm.to_json(),
            "diagnostics": self.diagnostics.iter().map(Diagnostic::to_json).collect::<Vec<_>>(),
        })
    }
}

/// The warning for a shared entry the farm left out because its `~/.claude` path is a link that reaches nothing.
fn dangling_diagnostic(rel: &str) -> Diagnostic {
    Diagnostic {
        code: "SHARED_ENTRY_DANGLING",
        severity: Severity::Warning,
        message: format!(
            "\"{rel}\" is shared, but ~/.claude/{rel} is a symlink that leads nowhere, so the farm does not link it and this identity keeps its own copy. Once the symlink leads somewhere, the next launch, or `agent-shim identity resync <identity>` in this directory, links the entry."
        ),
        subject: Some(rel.to_owned()),
        layer: None,
    }
}

/// Runs the whole pipeline for one launch.
pub fn resolve_decisions(
    input: &ResolveDecisionsInput<'_>,
) -> Result<ResolvedState, SettingsError> {
    let assembled = assemble_cascade(input.cascade);
    let flattened = flatten_layers(&assembled.layers, &input.facts.home)?;
    let classification =
        classify_entries(&top_level_names(input.facts), input.defaults, input.overlay);
    let resolved = resolve_all(&flattened, input.facts, &classification);
    let farm = plan_farm(
        input.facts,
        &resolved.decisions,
        &flattened,
        input.claude_home,
    );
    let mut diagnostics = assembled.diagnostics.clone();
    diagnostics.extend(resolved.diagnostics);
    diagnostics.extend(farm.dangling.iter().map(|rel| dangling_diagnostic(rel)));
    Ok(ResolvedState {
        assembled,
        flattened,
        classification,
        decisions: resolved.decisions,
        farm,
        diagnostics,
    })
}
