//! The configuration shapes defined as json-shape types: one definition each for the validator, the JSON Schema and the TypeScript declarations, so the three cannot disagree.
//!
//! A shape here is checked by `trilean-json-shape`, so the places it reports a refusal at are that crate's: an unknown key is reported at the key, and a union that matches no alternative at the field that does not match. The shapes that have not moved here are still parsed by `config_parse`, with the conventions of the Zod schemas they replace.

use std::sync::LazyLock;

use serde_json::{Map as PlainMap, Value};
use trilean_eval::PredicateNode;
use trilean_json_shape::{
    Definitions, Kind, Map, PathSegment, Shape, ShapeDef, Value as ShapeValue, check, normalise,
};

use crate::config_parse::{Issue, Parsed, expand_categories};
use crate::resolve::conditions::shape_value;

/// The category toggles as the files write them: `all` as shorthand for every shareable category at once, and the four categories a layer may switch. `secret` is never among them, since no layer may toggle it.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CategoryMap {
    pub all: Option<bool>,
    pub runtime: Option<bool>,
    pub history: Option<bool>,
    pub knowledge: Option<bool>,
    pub settings: Option<bool>,
}

/// The object form of a condition: every field present must hold.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct WhenObject {
    #[shape(pattern = "^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d|w)$")]
    #[serde(rename = "newerThan")]
    pub newer_than: Option<String>,
    #[shape(pattern = "^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d|w)$")]
    #[serde(rename = "olderThan")]
    pub older_than: Option<String>,
    #[shape(min = 1)]
    #[serde(rename = "maxSizeBytes")]
    pub max_size_bytes: Option<u64>,
    #[shape(min_length = 1)]
    pub branch: Option<String>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub env: Option<Map<String>>,
}

/// A condition: the object form, or a trilean predicate tree.
#[derive(Shape)]
#[serde(untagged)]
pub enum When {
    Object(WhenObject),
    Predicate(PredicateNode),
}

/// A flag with the condition it holds under.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Conditional {
    pub value: bool,
    pub when: When,
}

/// An entries value: a flag, or a flag with a condition.
#[derive(Shape)]
#[serde(untagged)]
pub enum EntryValue {
    Flag(bool),
    Conditional(Conditional),
}

/// The characters a JavaScript `\s` matches, as a class body.
const WHITESPACE: &str = "\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

/// The entries object: each key one of the categories, a slash, and a path that starts and ends with something other than white space, with no line break inside it; each value an entries value. The keys are held by a pattern, which a derive cannot attach to a map that is the document itself, so the shape is built by hand from the derived entries value.
static ENTRIES: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<EntryValue>(),
        ShapeDef::new(Kind::Map {
            values: Box::new(EntryValue::reference()),
            min_properties: None,
            key_pattern: Some(format!(
                "^(?:secret|runtime|history|knowledge|settings)/[^/{WHITESPACE}](?:.*[^{WHITESPACE}])?$"
            )),
        }),
    )
});

static CATEGORY_MAP: LazyLock<(Definitions, ShapeDef)> =
    LazyLock::new(|| (Definitions::of::<CategoryMap>(), CategoryMap::definition()));

/// The issues of a check as the keys from the document's root to each place, which is how every parse here reports them.
fn refusals(issues: Vec<trilean_json_shape::Issue>) -> Vec<Issue> {
    issues
        .into_iter()
        .map(|issue| Issue {
            path: issue
                .path
                .iter()
                .map(|segment| match segment {
                    PathSegment::Key(key) => key.clone(),
                    PathSegment::Index(index) => index.to_string(),
                })
                .collect(),
            aborts: true,
        })
        .collect()
}

/// A json-shape value as plain JSON.
fn plain(value: &ShapeValue) -> Option<Value> {
    serde_json::from_str(&serde_json::to_string(value).ok()?).ok()
}

/// A category map as the files write it, with `all` expanded: the value it parses to, or the places it is refused at.
///
/// # Errors
///
/// The issues found in the value.
pub fn category_map_result(value: &Value) -> Parsed {
    let (definitions, shape) = &*CATEGORY_MAP;
    let issues = check(definitions, shape, &shape_value(value));
    if !issues.is_empty() {
        return Err(refusals(issues));
    }
    let given: PlainMap<String, Value> = value.as_object().cloned().unwrap_or_default();
    Ok(expand_categories(&given))
}

/// An entries object: the value it parses to, with a predicate tree as the schema of trilean reads it, or the places it is refused at.
///
/// # Errors
///
/// The issues found in the value.
pub fn entries_result(value: &Value) -> Parsed {
    let (definitions, shape) = &*ENTRIES;
    let given = shape_value(value);
    let issues = check(definitions, shape, &given);
    if !issues.is_empty() {
        return Err(refusals(issues));
    }
    plain(&normalise(definitions, shape, &given)).ok_or_else(|| {
        vec![Issue {
            path: Vec::new(),
            aborts: true,
        }]
    })
}

/// A text of at least one character, as a list member or a record value: a newtype variant is the one way a derive attaches a constraint to a type that is not a field.
#[derive(Shape)]
#[serde(untagged)]
pub enum NonEmptyText {
    Text(#[shape(min_length = 1)] String),
}

/// The ways a virtual model picks among its members.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum SelectionMode {
    Ordered,
    MostAllowance,
    SoonestReset,
    Spread,
    Adaptive,
    LowestLatency,
    HighestSuccess,
    Cheapest,
}

/// A name that stands for several models, picked among by a mode.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct VirtualModel {
    pub mode: SelectionMode,
    #[shape(min_items = 1)]
    pub members: Vec<NonEmptyText>,
}

/// What a model costs per million tokens, in and out.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ModelPrices {
    #[shape(exclusive_min = 0)]
    pub input: f64,
    #[shape(exclusive_min = 0)]
    pub output: f64,
}

/// What a family of models is known to do, and which it picks among.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct FamilySettings {
    pub names: Option<Vec<NonEmptyText>>,
    pub mode: Option<SelectionMode>,
    #[shape(min = 1)]
    pub context: Option<u64>,
    pub vision: Option<bool>,
    pub tools: Option<bool>,
    pub thinking: Option<bool>,
}

/// A virtual model, or `null`, which removes what a shallower layer set.
#[derive(Shape)]
#[serde(untagged)]
pub enum VirtualModelOrRemoved {
    Model(VirtualModel),
    Removed,
}

/// A price list, or `null`.
#[derive(Shape)]
#[serde(untagged)]
pub enum ModelPricesOrRemoved {
    Prices(ModelPrices),
    Removed,
}

/// A family's settings, or `null`.
#[derive(Shape)]
#[serde(untagged)]
pub enum FamilySettingsOrRemoved {
    Settings(FamilySettings),
    Removed,
}

/// A model name, or `null`.
#[derive(Shape)]
#[serde(untagged)]
pub enum TierOrRemoved {
    Model(#[shape(min_length = 1)] String),
    Removed,
}

/// Models that stand for one another: two at least.
#[derive(Shape)]
#[serde(untagged)]
pub enum SameGroup {
    Models(#[shape(min_items = 2)] Vec<NonEmptyText>),
}

/// Two models that are never the same.
#[derive(Shape)]
#[serde(untagged)]
pub enum DistinctPair {
    Models(#[shape(min_items = 2, max_items = 2)] Vec<NonEmptyText>),
}

/// The tiers of a layer: each a model name or `null`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct TiersLayer {
    pub fable: Option<TierOrRemoved>,
    pub opus: Option<TierOrRemoved>,
    pub sonnet: Option<TierOrRemoved>,
    pub haiku: Option<TierOrRemoved>,
}

/// The models block of one layer: a definition may be `null`, which removes what a shallower layer set.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ModelsLayer {
    #[serde(rename = "pickerLabelSpaces")]
    pub picker_label_spaces: Option<bool>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub r#virtual: Option<Map<VirtualModelOrRemoved>>,
    pub tiers: Option<TiersLayer>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub prices: Option<Map<ModelPricesOrRemoved>>,
    pub hide: Option<Vec<NonEmptyText>>,
    pub show: Option<Vec<NonEmptyText>>,
    pub same: Option<Vec<SameGroup>>,
    pub distinct: Option<Vec<DistinctPair>>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub families: Option<Map<FamilySettingsOrRemoved>>,
}

/// The tiers of the global configuration: each a model name.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Tiers {
    #[shape(min_length = 1)]
    pub fable: Option<String>,
    #[shape(min_length = 1)]
    pub opus: Option<String>,
    #[shape(min_length = 1)]
    pub sonnet: Option<String>,
    #[shape(min_length = 1)]
    pub haiku: Option<String>,
}

/// The models block of the global configuration.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ModelsConfig {
    #[serde(rename = "pickerLabelSpaces")]
    pub picker_label_spaces: Option<bool>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub r#virtual: Option<Map<VirtualModel>>,
    pub tiers: Option<Tiers>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub prices: Option<Map<ModelPrices>>,
    pub hide: Option<Vec<NonEmptyText>>,
    pub show: Option<Vec<NonEmptyText>>,
    pub same: Option<Vec<SameGroup>>,
    pub distinct: Option<Vec<DistinctPair>>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub families: Option<Map<FamilySettings>>,
}

/// The sources of a credential block repeat the command options (`interactive`, `timeoutMs`) on each type that runs a command, since a shape has no inheritance.
/// Where the credential comes from, tried in the order a block lists them: the first that yields a token wins.
#[derive(Shape)]
#[serde(untagged)]
pub enum CredentialSource {
    Env(CredentialEnv),
    File(CredentialFile),
    Command(CredentialCommand),
    Op(CredentialOp),
    Keychain(CredentialKeychain),
    Literal(CredentialLiteral),
}

/// A token read from an environment variable.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CredentialEnv {
    #[shape(min_length = 1)]
    pub env: String,
}

/// A token read from a file: an absolute path, or one under the home directory.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CredentialFile {
    #[shape(pattern = "^(?:~/|/).*$")]
    pub file: String,
}

/// A token a command prints: the program first, which is named, then its arguments, which may be empty.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CredentialCommand {
    #[shape(min_items = 1, prefix_items(NonEmptyText))]
    pub command: Vec<String>,
    pub interactive: Option<bool>,
    #[serde(rename = "timeoutMs")]
    #[shape(min = 1)]
    pub timeout_ms: Option<u64>,
}

/// A token read from a 1Password reference.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CredentialOp {
    #[shape(pattern = "^op://.*$")]
    pub op: String,
    pub interactive: Option<bool>,
    #[serde(rename = "timeoutMs")]
    #[shape(min = 1)]
    pub timeout_ms: Option<u64>,
}

/// An item of the macOS keychain.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct KeychainItem {
    #[shape(min_length = 1)]
    pub service: String,
    #[shape(min_length = 1)]
    pub account: Option<String>,
}

/// A token read from the keychain.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CredentialKeychain {
    pub keychain: KeychainItem,
    pub interactive: Option<bool>,
    #[serde(rename = "timeoutMs")]
    #[shape(min = 1)]
    pub timeout_ms: Option<u64>,
}

/// A token written into the file itself, for a local proxy that needs none.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CredentialLiteral {
    #[shape(min_length = 1)]
    pub literal: String,
}

/// Where a cached token is kept.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CacheStore {
    Keychain,
    File,
}

/// How long a token is kept before the sources are asked again.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CredentialCache {
    #[shape(pattern = "^[1-9][0-9]*[smhd]$")]
    pub ttl: Option<String>,
    pub store: Option<CacheStore>,
}

/// What the credential is sent as, for an identity.
#[derive(Shape)]
pub enum IdentityTarget {
    #[serde(rename = "bearer")]
    Bearer,
    #[serde(rename = "apiKey")]
    ApiKey,
    #[serde(rename = "oauthToken")]
    OauthToken,
}

/// What the credential is sent as, for a provider.
#[derive(Shape)]
pub enum ProviderTarget {
    #[serde(rename = "bearer")]
    Bearer,
    #[serde(rename = "apiKey")]
    ApiKey,
}

/// An identity's credential block.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct IdentityCredential {
    #[shape(min_items = 1)]
    pub sources: Vec<CredentialSource>,
    pub target: Option<IdentityTarget>,
    pub cache: Option<CredentialCache>,
}

/// A provider's credential block.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ProviderCredential {
    #[shape(min_items = 1)]
    pub sources: Vec<CredentialSource>,
    pub target: Option<ProviderTarget>,
    pub cache: Option<CredentialCache>,
}

static IDENTITY_CREDENTIAL: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<IdentityCredential>(),
        IdentityCredential::definition(),
    )
});

static PROVIDER_CREDENTIAL: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<ProviderCredential>(),
        ProviderCredential::definition(),
    )
});

static MODELS_LAYER: LazyLock<(Definitions, ShapeDef)> =
    LazyLock::new(|| (Definitions::of::<ModelsLayer>(), ModelsLayer::definition()));

static MODELS_CONFIG: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<ModelsConfig>(),
        ModelsConfig::definition(),
    )
});

/// A value read as the shape: the value it parses to, or the places it is refused at.
fn read_as(shape: &(Definitions, ShapeDef), value: &Value) -> Parsed {
    let (definitions, root) = shape;
    let given = shape_value(value);
    let issues = check(definitions, root, &given);
    if !issues.is_empty() {
        return Err(refusals(issues));
    }
    plain(&normalise(definitions, root, &given)).ok_or_else(|| {
        vec![Issue {
            path: Vec::new(),
            aborts: true,
        }]
    })
}

/// The models block of one layer.
///
/// # Errors
///
/// The issues found in the value.
pub fn models_layer_result(value: &Value) -> Parsed {
    read_as(&MODELS_LAYER, value)
}

/// The models block of the global configuration.
///
/// # Errors
///
/// The issues found in the value.
pub fn models_config_result(value: &Value) -> Parsed {
    read_as(&MODELS_CONFIG, value)
}

/// An identity's credential block.
///
/// # Errors
///
/// The issues found in the value.
pub fn identity_credential_result(value: &Value) -> Parsed {
    read_as(&IDENTITY_CREDENTIAL, value)
}

/// A provider's credential block.
///
/// # Errors
///
/// The issues found in the value.
pub fn provider_credential_result(value: &Value) -> Parsed {
    read_as(&PROVIDER_CREDENTIAL, value)
}
