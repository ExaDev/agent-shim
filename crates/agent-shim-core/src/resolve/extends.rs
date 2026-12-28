//! Linearising a configuration profile's `extends` graph into the layers of the cascade.

use serde_json::Value;

use super::types::{Diagnostic, Layer, LayerId, LayerKind, Severity};

/// One configuration profile as loaded from disk, with the order its entries keys were written in.
pub struct ProfileSource {
    pub profile: Value,
    pub entry_order: Option<Vec<String>>,
    /// Where it was loaded from, for diagnostics; the profile's name when absent.
    pub filepath: Option<String>,
}

/// Loads a profile by name, or None when no profile of that name exists. Injected, so nothing in the resolver reads a file.
pub type ProfileLoader<'a> = &'a dyn Fn(&str) -> Option<ProfileSource>;

/// The profiles an `extends` chain visits, base first, and anything that went wrong resolving it.
pub struct LinearisedProfiles {
    /// Every profile appears exactly once, after everything it extends.
    pub order: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
}

fn extends_of(profile: &Value) -> Vec<String> {
    profile
        .get("extends")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

struct Walk<'a> {
    load: ProfileLoader<'a>,
    /// The current depth-first path: a name already on it is a genuine cycle.
    stack: Vec<String>,
    /// Every name already emitted anywhere in the walk: a name in it is a diamond, two branches sharing a base, and is skipped rather than emitted again.
    visited: Vec<String>,
    order: Vec<String>,
    diagnostics: Vec<Diagnostic>,
}

impl Walk<'_> {
    fn visit(&mut self, name: &str) {
        if self.stack.iter().any(|on_path| on_path == name) {
            let mut path = self.stack.clone();
            path.push(name.to_owned());
            self.diagnostics.push(Diagnostic {
                code: "EXTENDS_CYCLE",
                severity: Severity::Error,
                message: format!("Circular profile extends: {}. The cycle is broken here and \"{name}\" is not applied twice.", path.join(" -> ")),
                subject: Some(name.to_owned()),
                layer: None,
            });
            return;
        }
        if self.visited.iter().any(|seen| seen == name) {
            return;
        }
        let Some(source) = (self.load)(name) else {
            self.diagnostics.push(Diagnostic {
                code: "MISSING_PROFILE",
                severity: Severity::Error,
                message: format!("Configuration profile \"{name}\" does not exist."),
                subject: Some(name.to_owned()),
                layer: None,
            });
            self.visited.push(name.to_owned());
            return;
        };
        self.stack.push(name.to_owned());
        for dependency in extends_of(&source.profile) {
            self.visit(&dependency);
        }
        self.stack.pop();
        self.visited.push(name.to_owned());
        self.order.push(name.to_owned());
    }
}

/// Linearises a profile's `extends` graph into a base-first order. Emission is post-order, so `c extends [a, b]` where both extend `base` gives `[base, a, b, c]`, never `[base, a, base, b, c]`.
pub fn linearise_profile(root: &str, load: ProfileLoader<'_>) -> LinearisedProfiles {
    let mut walk = Walk {
        load,
        stack: Vec::new(),
        visited: Vec::new(),
        order: Vec::new(),
        diagnostics: Vec::new(),
    };
    walk.visit(root);
    LinearisedProfiles {
        order: walk.order,
        diagnostics: walk.diagnostics,
    }
}

/// The layers a profile's `extends` chain makes, base first, numbered from `start_id`, with the id the next layer takes.
pub struct ProfileLayers {
    pub layers: Vec<Layer>,
    pub next_id: LayerId,
    pub diagnostics: Vec<Diagnostic>,
}

/// Turns a profile's `extends` chain into cascade layers, base first, starting at `start_id`.
pub fn profile_layers(root: &str, load: ProfileLoader<'_>, start_id: LayerId) -> ProfileLayers {
    let LinearisedProfiles { order, diagnostics } = linearise_profile(root, load);
    let mut layers = Vec::new();
    let mut next_id = start_id;
    for name in order {
        let Some(source) = load(&name) else { continue };
        let part = |key: &str| source.profile.get(key).cloned();
        layers.push(Layer {
            id: next_id,
            kind: LayerKind::ConfigProfile,
            source: source.filepath.clone().unwrap_or(name),
            categories: part("categories"),
            entries: part("entries"),
            entry_order: source.entry_order.clone(),
            launch: part("launch"),
            models: part("models"),
        });
        next_id += 1;
    }
    ProfileLayers {
        layers,
        next_id,
        diagnostics,
    }
}
