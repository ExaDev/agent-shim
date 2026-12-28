//! Assembling the ordered layers of the cascade from the files that were read: the global config, a configuration profile and its `extends` chain, each directory from the home directory down to the working one, and command-line overrides.

use serde_json::Value;

use super::extends::{ProfileLoader, profile_layers};
use super::types::{Diagnostic, Layer, LayerId, LayerKind};
use crate::path_join::{dirname, resolve_absolute};

/// `cwd` and every ancestor of it, shallowest first, the way Claude Code resolves nested `CLAUDE.md` files. The walk stops at, and includes, the limit directory (the home directory by default), or at the filesystem root when `cwd` is not beneath the limit. A directory that cannot be read stops the walk there rather than failing the launch. `cwd` is already a real path, since resolving links is the caller's work.
pub fn walk_directory_ancestors(
    cwd: &str,
    home: &str,
    limit: Option<&str>,
    is_readable: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let limit = resolve_absolute(limit.unwrap_or(home));
    let mut collected = Vec::new();
    let mut current = resolve_absolute(cwd);
    loop {
        if !is_readable(&current) {
            break;
        }
        collected.push(current.clone());
        if current == limit {
            break;
        }
        let parent = dirname(&current);
        if parent == current {
            break;
        }
        current = parent;
    }
    collected.reverse();
    collected
}

/// One configuration file as read: its settings, the order its entries keys were written in, and where it came from.
pub struct ConfigSource {
    pub config: Value,
    pub entry_order: Option<Vec<String>>,
    pub filepath: String,
}

/// The up to three sources that can apply at one directory level: the committed `.agent-shim.json`, this user's own directory rules for exactly this path in file order, and the ignored `.agent-shim.local.json`.
pub struct DirectoryLevel {
    pub dir: String,
    pub portable: Option<ConfigSource>,
    pub rules: Vec<ConfigSource>,
    pub portable_local: Option<ConfigSource>,
}

/// One-off overrides from the command line or environment, composed last so they beat everything.
#[derive(Clone, Debug)]
pub struct CliOverride {
    pub categories: Option<Value>,
    pub entries: Option<Value>,
    pub entry_order: Option<Vec<String>>,
    pub launch: Option<Value>,
}

/// Everything the assembly needs, all of it already loaded.
pub struct CascadeInput<'a> {
    pub global_config: Option<ConfigSource>,
    /// The configuration profile the caller's own precedence rules chose.
    pub base_config_profile: Option<String>,
    pub load_profile: ProfileLoader<'a>,
    /// Directory levels, shallowest first, as `walk_directory_ancestors` makes them.
    pub levels: Vec<DirectoryLevel>,
    pub cli_override: Option<CliOverride>,
}

/// The assembled cascade: the layers in order, and what the walk itself decided.
pub struct AssembledCascade {
    pub layers: Vec<Layer>,
    pub diagnostics: Vec<Diagnostic>,
    /// The deepest directory-level `identity` pin met, a safety net beneath an explicit `@name`.
    pub identity_pin: Option<String>,
    /// The deepest directory-level `configProfile` selection met.
    pub directory_config_profile: Option<String>,
}

fn layer_of(id: LayerId, kind: LayerKind, source: &ConfigSource) -> Layer {
    let part = |key: &str| source.config.get(key).cloned();
    Layer {
        id,
        kind,
        source: source.filepath.clone(),
        categories: part("categories"),
        entries: part("entries"),
        entry_order: source.entry_order.clone(),
        launch: part("launch"),
        models: part("models"),
    }
}

/// Assembles the full ordered layer sequence: the global config, then the base profile's `extends` chain, then every directory level shallowest first, then the command-line overrides. Within a level the committed file folds first, then this user's rules for the path, then the ignored local file, so the most personal source wins. A source that names a `configProfile` brings that profile's whole chain in before its own inline settings.
pub fn assemble_cascade(input: &CascadeInput<'_>) -> AssembledCascade {
    let mut layers: Vec<Layer> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut next_id: LayerId = 0;
    let mut identity_pin: Option<String> = None;
    let mut directory_config_profile: Option<String> = None;
    if let Some(global) = &input.global_config {
        layers.push(layer_of(next_id, LayerKind::GlobalConfig, global));
        next_id += 1;
    }
    if let Some(profile) = &input.base_config_profile {
        let resolved = profile_layers(profile, input.load_profile, next_id);
        layers.extend(resolved.layers);
        diagnostics.extend(resolved.diagnostics);
        next_id = resolved.next_id;
    }
    for level in &input.levels {
        let mut sources: Vec<(LayerKind, &ConfigSource)> = Vec::new();
        if let Some(portable) = &level.portable {
            sources.push((LayerKind::Portable, portable));
        }
        sources.extend(
            level
                .rules
                .iter()
                .map(|rule| (LayerKind::DirectoryRule, rule)),
        );
        if let Some(local) = &level.portable_local {
            sources.push((LayerKind::PortableLocal, local));
        }
        for (kind, source) in sources {
            if let Some(identity) = source.config.get("identity").and_then(Value::as_str) {
                identity_pin = Some(identity.to_owned());
            }
            if let Some(profile) = source.config.get("configProfile").and_then(Value::as_str) {
                directory_config_profile = Some(profile.to_owned());
                let resolved = profile_layers(profile, input.load_profile, next_id);
                layers.extend(resolved.layers);
                diagnostics.extend(resolved.diagnostics);
                next_id = resolved.next_id;
            }
            layers.push(layer_of(next_id, kind, source));
            next_id += 1;
        }
    }
    if let Some(overrides) = &input.cli_override {
        layers.push(Layer {
            id: next_id,
            kind: LayerKind::CliOverride,
            source: "command line".to_owned(),
            categories: overrides.categories.clone(),
            entries: overrides.entries.clone(),
            entry_order: overrides.entry_order.clone(),
            launch: overrides.launch.clone(),
            models: None,
        });
    }
    AssembledCascade {
        layers,
        diagnostics,
        identity_pin,
        directory_config_profile,
    }
}
