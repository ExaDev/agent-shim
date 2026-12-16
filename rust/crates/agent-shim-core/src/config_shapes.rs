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
use crate::statusline_shape::StatuslineLayer;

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

/// What each category holds: the literal names and globs of the top-level entries of the Claude directory that belong to it, as the shipped classification and a person's local overlay write them. A category lists no empty text.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CategoryClassification {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub secret: Vec<NonEmptyText>,
    pub runtime: Vec<NonEmptyText>,
    pub history: Vec<NonEmptyText>,
    pub knowledge: Vec<NonEmptyText>,
    pub settings: Vec<NonEmptyText>,
}

/// The local overlay of the classification: any subset of the lists, which answers what category a new entry is without editing the shipped one.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CategoryClassificationOverlay {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub secret: Option<Vec<NonEmptyText>>,
    pub runtime: Option<Vec<NonEmptyText>>,
    pub history: Option<Vec<NonEmptyText>>,
    pub knowledge: Option<Vec<NonEmptyText>>,
    pub settings: Option<Vec<NonEmptyText>>,
}

static CATEGORY_CLASSIFICATION: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<CategoryClassification>(),
        CategoryClassification::definition(),
    )
});

static CATEGORY_CLASSIFICATION_OVERLAY: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<CategoryClassificationOverlay>(),
        CategoryClassificationOverlay::definition(),
    )
});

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
            message: issue.message,
            kind: issue.kind,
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
    plain(&normalise(definitions, shape, &given))
        .ok_or_else(|| vec![Issue::new(Vec::new(), true, "cannot be read as JSON")])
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
    #[shape(pattern = "^(?:~/|/)(?:.|[\n\r\u{2028}\u{2029}])*$")]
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
    #[shape(pattern = "^op://(?:.|[\n\r\u{2028}\u{2029}])*$")]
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

/// A name a project file may use, and a new profile, provider or identity may be given: a letter or digit first, then letters, digits, dots, dashes, underscores and at signs, within the longest a name may be. The count in the pattern is `MAX_NAME_BYTES` less the first character, which a test holds to the constant.
#[derive(Shape)]
#[serde(untagged)]
pub enum FileName {
    Name(#[shape(pattern = "^[A-Za-z0-9][A-Za-z0-9._@-]{0,196}$")] String),
}

/// A name in the person's own configuration, which may be one stored under an older rule but must stay inside its directory: not `.` or `..`, no path separator or NUL, at most as many bytes as the longest a name may be.
#[derive(Shape)]
#[serde(untagged)]
pub enum StoredName {
    Name(
        #[shape(
            pattern = "^(?:[^./\\\\\0][^/\\\\\0]*|\\.[^./\\\\\0][^/\\\\\0]*|\\.\\.[^/\\\\\0]+)$",
            max_length_utf16 = 197,
            max_length_utf8 = 197
        )]
        String,
    ),
}

/// An identity's display label: single-line text with no control characters, line or paragraph separators, or white space at either end, within the longest a name may be in characters (code points, which is what the published `maxLength` counts).
#[derive(Shape)]
#[serde(untagged)]
pub enum IdentityLabel {
    Text(
        #[shape(
            pattern = "^[^\u{0}-\u{1f}\u{7f}-\u{9f}\u{2028}\u{2029} \u{a0}\u{1680}\u{2000}-\u{200a}\u{202f}\u{205f}\u{3000}\u{feff}](?:[^\u{0}-\u{1f}\u{7f}-\u{9f}\u{2028}\u{2029}]*[^\u{0}-\u{1f}\u{7f}-\u{9f}\u{2028}\u{2029} \u{a0}\u{1680}\u{2000}-\u{200a}\u{202f}\u{205f}\u{3000}\u{feff}])?$",
            max_length = 197
        )]
        String,
    ),
}

/// The agents an identity can belong to.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Codex,
}

/// What a grant lets the grantee do with a session.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum GrantFeature {
    RemoteControl,
    Artifacts,
    Connectors,
    ServerTools,
}

/// Every session of the identity.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum AllSessions {
    All,
}

/// Which sessions a grant covers: all of them, or the named ones.
#[derive(Shape)]
#[serde(untagged)]
pub enum GrantSessions {
    All(AllSessions),
    Named(#[shape(min_items = 1)] Vec<NonEmptyText>),
}

/// Another identity's right to use a feature of this one.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct IdentityGrant {
    pub to: FileName,
    #[shape(min_items = 1)]
    pub features: Vec<GrantFeature>,
    pub sessions: Option<GrantSessions>,
}

/// The login each tool surface uses, by the name of the identity that holds it.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ToolLogins {
    pub design: Option<FileName>,
    #[serde(rename = "claude-test")]
    pub claude_test: Option<FileName>,
    pub pages: Option<FileName>,
    pub triggers: Option<FileName>,
    #[serde(rename = "web-search")]
    pub web_search: Option<FileName>,
    #[serde(rename = "web-fetch")]
    pub web_fetch: Option<FileName>,
}

/// The days of the week, as `--anchor` takes them.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

/// A wall-clock time on some weekdays. A `timeZone` is checked against the host's zone database, which a shape cannot hold, so the parse that reads this type does it afterwards.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    #[shape(min_items = 1, unique_items)]
    pub days: Vec<Weekday>,
    #[shape(pattern = "^(?:[01][0-9]|2[0-3]):[0-5][0-9]$")]
    pub time: String,
    #[serde(rename = "timeZone")]
    #[shape(min_length = 1)]
    pub time_zone: Option<String>,
}

/// An identity's own `identity.json`.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub agent: Option<Agent>,
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub name: FileName,
    pub label: Option<IdentityLabel>,
    #[serde(rename = "defaultConfigProfile")]
    pub default_config_profile: Option<StoredName>,
    pub provider: Option<StoredName>,
    #[serde(rename = "allowAmbientCredential")]
    #[shape(default_value = false)]
    pub allow_ambient_credential: Option<bool>,
    pub credential: Option<IdentityCredential>,
    #[shape(min_items = 1)]
    pub grants: Option<Vec<IdentityGrant>>,
    #[serde(rename = "toolLogins")]
    pub tool_logins: Option<ToolLogins>,
    #[shape(min_items = 1)]
    pub anchors: Option<Vec<Anchor>>,
}

/// What a directory rule, a project file or the active-identity file may name: a concrete identity, or `pool:` and the name of a pool, which has the identity alphabet less the at sign.
#[derive(Shape)]
#[serde(untagged)]
pub enum IdentitySelector {
    Selector(
        #[shape(
            pattern = "^(?:pool:[A-Za-z0-9][A-Za-z0-9._-]*|[A-Za-z0-9][A-Za-z0-9._@-]{0,196})$"
        )]
        String,
    ),
}

/// The members every configuration source shares: a profile, a directory rule and a project file.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct SourceBase {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub categories: Option<CategoryMap>,
    #[shape(
        property_names = "^(?:secret|runtime|history|knowledge|settings)/[^/\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}](?:.*[^\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}])?$"
    )]
    pub entries: Option<Map<EntryValue>>,
    pub models: Option<ModelsLayer>,
}

/// The launch flags that do not name a provider.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct LaunchBase {
    #[serde(rename = "skipPermissions")]
    pub skip_permissions: Option<bool>,
    #[serde(rename = "remoteControl")]
    pub remote_control: Option<bool>,
    pub headroom: Option<bool>,
    #[serde(rename = "trackUsage")]
    pub track_usage: Option<bool>,
    #[serde(rename = "claudeVersion")]
    #[shape(pattern = "^[0-9]+(?:\\.[0-9]+)*$")]
    pub claude_version: Option<String>,
    #[shape(pattern = "^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d|w)$")]
    pub delay: Option<String>,
    pub pause: Option<bool>,
    pub explain: Option<bool>,
    /// Each entry's syntax is checked after the shape, by the proxy bypass rules.
    #[serde(rename = "proxyBypass")]
    pub proxy_bypass: Option<Vec<String>>,
    pub statusline: Option<StatuslineLayer>,
}

/// Launch flags as the global configuration and the stored files write them: the provider is a stored name.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub provider: Option<StoredName>,
    #[serde(flatten)]
    pub flags: LaunchBase,
}

/// Launch flags as a project file writes them: the provider is a file name.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PortableLaunch {
    pub provider: Option<FileName>,
    #[serde(flatten)]
    pub flags: LaunchBase,
}

/// A configuration profile.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConfigProfile {
    #[serde(flatten)]
    pub source: SourceBase,
    pub description: Option<String>,
    pub extends: Option<Vec<StoredName>>,
    pub launch: Option<Launch>,
}

/// One rule of the directory rules file.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct DirectoryRule {
    #[serde(flatten)]
    pub source: SourceBase,
    pub extends: Option<Vec<StoredName>>,
    pub launch: Option<Launch>,
    #[shape(min_length = 1)]
    pub path: String,
    #[serde(rename = "configProfile")]
    pub config_profile: Option<StoredName>,
    pub identity: Option<IdentitySelector>,
    pub when: Option<When>,
}

/// The directory rules file.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct DirectoryRules {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub rules: Vec<DirectoryRule>,
}

/// A project's portable configuration file: a profile that names files and not stored names.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PortableConfig {
    #[serde(flatten)]
    pub source: SourceBase,
    pub extends: Option<Vec<FileName>>,
    pub launch: Option<PortableLaunch>,
    #[serde(rename = "configProfile")]
    pub config_profile: Option<FileName>,
    pub identity: Option<IdentitySelector>,
    pub when: Option<When>,
}

static LAUNCH: LazyLock<(Definitions, ShapeDef)> =
    LazyLock::new(|| (Definitions::of::<Launch>(), Launch::definition()));

static CONFIG_PROFILE: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<ConfigProfile>(),
        ConfigProfile::definition(),
    )
});

static DIRECTORY_RULES: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<DirectoryRules>(),
        DirectoryRules::definition(),
    )
});

static PORTABLE_CONFIG: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<PortableConfig>(),
        PortableConfig::definition(),
    )
});

/// How an identity is picked from a pool.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum PoolPreference {
    Score,
    Listed,
}

/// A pool member that is picked only when a condition holds.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ConditionalMember {
    pub identity: IdentitySelector,
    pub when: When,
}

/// A pool member: an identity (or another pool, as `pool:` and its name), or one with a condition.
#[derive(Shape)]
#[serde(untagged)]
pub enum PoolMember {
    Selector(IdentitySelector),
    Conditional(ConditionalMember),
}

/// A named pool of identities. The rules between its settings (compacting needs resuming, a utilisation needs compacting) and that no identity is listed twice are checked after the shape.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Pool {
    #[shape(min_items = 1)]
    pub identities: Vec<PoolMember>,
    pub preference: Option<PoolPreference>,
    #[serde(rename = "resumeOnLimit")]
    pub resume_on_limit: Option<bool>,
    #[serde(rename = "compactBeforeLimit")]
    pub compact_before_limit: Option<bool>,
    #[serde(rename = "compactAtUtilisation")]
    #[shape(min = 1, max = 100)]
    pub compact_at_utilisation: Option<u32>,
}

/// What a job's session is started as: an identity, or a pool.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct JobIdentity {
    pub identity: IdentitySelector,
}

/// A pool's name, as a job names the pool it runs against.
#[derive(Shape)]
#[serde(untagged)]
pub enum PoolName {
    Name(#[shape(pattern = "^[A-Za-z0-9][A-Za-z0-9._-]*$")] String),
}

/// A job runs against a pool.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PoolTarget {
    pub pool: PoolName,
}

/// What a job runs against.
#[derive(Shape)]
#[serde(untagged)]
pub enum JobTarget {
    Identity(JobIdentity),
    Pool(PoolTarget),
}

/// A quota window a job can be tied to.
#[derive(Shape)]
pub enum QuotaWindow {
    #[serde(rename = "fiveHour")]
    FiveHour,
    #[serde(rename = "sevenDay")]
    SevenDay,
}

/// A job that runs at wall-clock times.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AtTrigger {
    #[shape(min_items = 1)]
    pub at: Vec<Anchor>,
}

/// A job that runs a set time before a quota window resets.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct BeforeResetTrigger {
    #[serde(rename = "beforeReset")]
    pub before_reset: QuotaWindow,
    #[shape(pattern = "^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d|w)$")]
    pub lead: String,
}

/// When a job runs.
#[derive(Shape)]
#[serde(untagged)]
pub enum JobTrigger {
    At(AtTrigger),
    BeforeReset(BeforeResetTrigger),
}

/// A scheduled job.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub target: JobTarget,
    pub trigger: JobTrigger,
    #[shape(min_length = 1)]
    pub prompt: String,
    #[shape(min_length = 1)]
    pub cwd: String,
    #[shape(pattern = "^(?:0|[1-9][0-9]*)(?:ms|s|m|h|d|w)$")]
    pub timeout: String,
    #[shape(min_length = 1)]
    pub model: Option<String>,
    #[serde(rename = "allowedTools")]
    #[shape(min_items = 1)]
    pub allowed_tools: Option<Vec<NonEmptyText>>,
}

/// How the compression trades size and cache hits.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum HeadroomMode {
    Cache,
    Token,
}

/// What the compression does with what it removes.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum Ccr {
    Default,
    Lossless,
    None,
}

/// The release channel of the compression layer.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum RolloutChannel {
    Beta,
    Canary,
    Dev,
}

/// The compression layer's settings. That a channel allows the options set is checked after the shape.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Headroom {
    #[shape(min_length = 1)]
    pub source: Option<String>,
    #[serde(rename = "idleShutdownMinutes")]
    #[shape(min = 1)]
    pub idle_shutdown_minutes: Option<u64>,
    pub mode: Option<HeadroomMode>,
    #[serde(rename = "targetRatio")]
    #[shape(exclusive_min = 0, max = 1)]
    pub target_ratio: Option<f64>,
    pub ccr: Option<Ccr>,
    #[serde(rename = "rolloutChannel")]
    pub rollout_channel: Option<RolloutChannel>,
    #[serde(rename = "interceptToolResults")]
    pub intercept_tool_results: Option<bool>,
    #[serde(rename = "readMaturation")]
    pub read_maturation: Option<bool>,
}

/// The front door's settings.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Frontdoor {
    #[serde(rename = "idleShutdownMinutes")]
    #[shape(min = 1)]
    pub idle_shutdown_minutes: Option<u64>,
}

/// How updates are applied.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    Off,
    Notify,
    Auto,
}

/// The updater's settings.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub mode: Option<UpdateMode>,
}

/// The global configuration file.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct GlobalConfig {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    #[serde(rename = "defaultConfigProfile")]
    pub default_config_profile: Option<StoredName>,
    #[serde(rename = "walkUpLimit")]
    #[shape(min_length = 1)]
    pub walk_up_limit: Option<String>,
    pub categories: Option<CategoryMap>,
    #[shape(
        property_names = "^(?:secret|runtime|history|knowledge|settings)/[^/\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}](?:.*[^\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}])?$"
    )]
    pub entries: Option<Map<EntryValue>>,
    pub launch: Option<Launch>,
    pub headroom: Option<Headroom>,
    pub frontdoor: Option<Frontdoor>,
    pub update: Option<Update>,
    #[shape(property_names = "^[A-Za-z0-9][A-Za-z0-9._-]*$")]
    pub pools: Option<Map<Pool>>,
    pub models: Option<ModelsConfig>,
    #[shape(property_names = "^[A-Za-z0-9][A-Za-z0-9._-]*$")]
    pub jobs: Option<Map<Job>>,
}

static GLOBAL_CONFIG: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<GlobalConfig>(),
        GlobalConfig::definition(),
    )
});

/// The tiers a provider's models are filed under.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeTier {
    Fable,
    Opus,
    Sonnet,
    Haiku,
}

/// A model a provider offers in the picker. That no model is listed twice is checked after the shape.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct PickerModel {
    #[shape(min_length = 1)]
    pub model: String,
    pub tier: ClaudeTier,
    #[shape(min_length = 1)]
    pub label: Option<String>,
    #[shape(min_length = 1)]
    pub description: Option<String>,
}

/// A source the model list is fetched from. The URL is parsed by the host after the shape.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct Catalogue {
    pub tier: ClaudeTier,
    #[shape(min_items = 1)]
    pub include: Option<Vec<NonEmptyText>>,
    #[shape(min_items = 1)]
    pub exclude: Option<Vec<NonEmptyText>>,
    pub url: Option<String>,
}

/// A rule that sends a request to another provider when a condition holds.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct ProviderRoute {
    pub when: When,
    pub provider: StoredName,
    #[shape(min_length = 1)]
    pub model: Option<String>,
}

/// What happens to the server's own tools.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum ServerTools {
    Forward,
    Drop,
}

/// What happens to tool references.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum ToolReferences {
    Forward,
    Text,
}

/// The only value of an http provider's `kind`.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum HttpKind {
    Http,
}

/// The only value of a codex provider's `kind`.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum CodexKind {
    Codex,
}

/// The only value of an antigravity provider's `kind`.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum AntigravityKind {
    Antigravity,
}

/// The only value of a router's `kind`.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum RouterKind {
    Router,
}

/// A provider that speaks the messages protocol over HTTP: the kind a provider is when it names none. Its base URL, and that the environment names no reserved variable and no model that does not exist, are checked after the shape.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct HttpProvider {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub kind: Option<HttpKind>,
    #[serde(rename = "displayName")]
    #[shape(min_length = 1)]
    pub display_name: String,
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    #[serde(rename = "connectTimeoutMs")]
    #[shape(min = 1, max = 2147483647)]
    pub connect_timeout_ms: Option<u32>,
    pub credential: ProviderCredential,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub env: Option<Map<String>>,
    #[serde(rename = "pickerModels")]
    pub picker_models: Option<Vec<PickerModel>>,
    pub catalogue: Option<Catalogue>,
    pub routes: Option<Vec<ProviderRoute>>,
    #[serde(rename = "serverTools")]
    pub server_tools: Option<ServerTools>,
    #[serde(rename = "toolReferences")]
    pub tool_references: Option<ToolReferences>,
}

/// How hard a codex model thinks.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum CodexEffort {
    None,
    Low,
    Medium,
    High,
}

/// How a codex provider signs in.
#[derive(Shape)]
#[serde(rename_all = "kebab-case")]
pub enum CodexLogin {
    CodexCli,
    ChatgptSignIn,
}

/// The codex model each tier uses.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexModels {
    #[shape(min_length = 1)]
    pub fable: Option<String>,
    #[shape(min_length = 1)]
    pub opus: Option<String>,
    #[shape(min_length = 1)]
    pub sonnet: Option<String>,
    #[shape(min_length = 1)]
    pub haiku: Option<String>,
}

/// A codex provider's own settings.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexConfig {
    #[serde(rename = "defaultModel")]
    #[shape(min_length = 1)]
    pub default_model: Option<String>,
    pub models: Option<CodexModels>,
    pub effort: Option<CodexEffort>,
    pub login: Option<CodexLogin>,
}

/// A provider that runs on the codex CLI.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct CodexProvider {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub kind: CodexKind,
    #[serde(rename = "displayName")]
    #[shape(min_length = 1)]
    pub display_name: String,
    pub credential: ProviderCredential,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub env: Option<Map<String>>,
    #[serde(rename = "pickerModels")]
    pub picker_models: Option<Vec<PickerModel>>,
    pub codex: Option<CodexConfig>,
}

/// Where an antigravity provider runs.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum AntigravityMode {
    Cloud,
    Local,
}

/// How hard an antigravity model thinks.
#[derive(Shape)]
#[serde(rename_all = "lowercase")]
pub enum AntigravityEffort {
    None,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

/// The model, or the models tried in order, a tier maps to.
#[derive(Shape)]
#[serde(untagged)]
pub enum AntigravityModelTarget {
    One(NonEmptyText),
    Several(#[shape(min_items = 1)] Vec<NonEmptyText>),
}

/// An antigravity provider's cloud settings. The endpoint is parsed by the host after the shape.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AntigravityCloud {
    pub endpoint: Option<String>,
    #[serde(rename = "projectId")]
    #[shape(min_length = 1)]
    pub project_id: Option<String>,
    #[shape(min_length = 1)]
    pub location: Option<String>,
}

/// An antigravity provider's local settings.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AntigravityLocal {
    #[shape(min_items = 1)]
    pub command: Option<Vec<NonEmptyText>>,
    #[serde(rename = "socketPath")]
    #[shape(min_length = 1)]
    pub socket_path: Option<String>,
}

/// An antigravity provider's own settings.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AntigravityConfig {
    pub mode: Option<AntigravityMode>,
    #[serde(rename = "defaultModel")]
    #[shape(min_length = 1)]
    pub default_model: Option<String>,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub models: Option<Map<AntigravityModelTarget>>,
    #[serde(rename = "degradeDownTiers")]
    pub degrade_down_tiers: Option<bool>,
    pub effort: Option<AntigravityEffort>,
    pub cloud: Option<AntigravityCloud>,
    pub local: Option<AntigravityLocal>,
}

/// A provider that runs on antigravity.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct AntigravityProvider {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub kind: AntigravityKind,
    #[serde(rename = "displayName")]
    #[shape(min_length = 1)]
    pub display_name: String,
    pub credential: ProviderCredential,
    #[shape(property_names = "^(?:.|[\n\r\u{2028}\u{2029}])+$")]
    pub env: Option<Map<String>>,
    #[serde(rename = "pickerModels")]
    pub picker_models: Option<Vec<PickerModel>>,
    pub antigravity: Option<AntigravityConfig>,
}

/// A provider that only routes to others.
#[derive(Shape)]
#[serde(deny_unknown_fields)]
pub struct RouterProvider {
    #[serde(rename = "$schema")]
    pub schema: Option<String>,
    pub kind: RouterKind,
    #[serde(rename = "displayName")]
    #[shape(min_length = 1)]
    pub display_name: String,
}

/// A provider: the shape its `kind` names, an http provider when it names none. A document is read as the one shape its `kind` names, and not as the union of them, so a refusal names the field that is wrong and not the document.
#[derive(Shape)]
#[serde(untagged)]
pub enum Provider {
    Http(HttpProvider),
    Codex(CodexProvider),
    Antigravity(AntigravityProvider),
    Router(RouterProvider),
}

static HTTP_PROVIDER: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<HttpProvider>(),
        HttpProvider::definition(),
    )
});

static CODEX_PROVIDER: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<CodexProvider>(),
        CodexProvider::definition(),
    )
});

static ANTIGRAVITY_PROVIDER: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<AntigravityProvider>(),
        AntigravityProvider::definition(),
    )
});

static ROUTER_PROVIDER: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<RouterProvider>(),
        RouterProvider::definition(),
    )
});

static IDENTITY: LazyLock<(Definitions, ShapeDef)> =
    LazyLock::new(|| (Definitions::of::<Identity>(), Identity::definition()));

static WHEN: LazyLock<(Definitions, ShapeDef)> =
    LazyLock::new(|| (Definitions::of::<When>(), When::definition()));

static ENTRY_VALUE: LazyLock<(Definitions, ShapeDef)> =
    LazyLock::new(|| (Definitions::of::<EntryValue>(), EntryValue::definition()));

static IDENTITY_CREDENTIAL: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<IdentityCredential>(),
        IdentityCredential::definition(),
    )
});

static CREDENTIAL_SOURCE: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<CredentialSource>(),
        CredentialSource::definition(),
    )
});

static IDENTITY_LABEL: LazyLock<(Definitions, ShapeDef)> = LazyLock::new(|| {
    (
        Definitions::of::<IdentityLabel>(),
        IdentityLabel::definition(),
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
    plain(&normalise(definitions, root, &given))
        .ok_or_else(|| vec![Issue::new(Vec::new(), true, "cannot be read as JSON")])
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

/// One source entry of a credential block.
///
/// # Errors
///
/// The issues found in the value.
pub fn credential_source_result(value: &Value) -> Parsed {
    read_as(&CREDENTIAL_SOURCE, value)
}

/// Whether `text` satisfies `IdentityLabel`'s single-line non-whitespace-bounded rule.
#[must_use]
pub fn is_valid_identity_label(text: &str) -> bool {
    read_as(&IDENTITY_LABEL, &Value::String(text.to_owned())).is_ok()
}

/// A `when` condition, in either of its forms.
///
/// # Errors
///
/// The issues found in the value.
pub fn when_result(value: &Value) -> Parsed {
    read_as(&WHEN, value)
}

/// An entries value: a boolean, or a boolean guarded by a `when`.
///
/// # Errors
///
/// The issues found in the value.
pub fn entry_value_result(value: &Value) -> Parsed {
    read_as(&ENTRY_VALUE, value)
}

/// A provider's credential block.
///
/// # Errors
///
/// The issues found in the value.
pub fn provider_credential_result(value: &Value) -> Parsed {
    read_as(&PROVIDER_CREDENTIAL, value)
}

/// The places in `anchors`, which sit at `at` in the document, whose `timeZone` is a string the host does not know as a zone: the check is the host's, so it runs over the value as given, whatever else is wrong with it.
fn unknown_time_zones_in(
    anchors: &Value,
    at: &[String],
    is_time_zone: crate::config_schema::TimeZoneCheck<'_>,
) -> Vec<Issue> {
    let Some(anchors) = anchors.as_array() else {
        return Vec::new();
    };
    anchors
        .iter()
        .enumerate()
        .filter_map(|(position, anchor)| {
            let zone = anchor.get("timeZone")?.as_str()?;
            (!is_time_zone(zone)).then(|| {
                Issue::new(
                    [at, &[position.to_string(), "timeZone".to_owned()]].concat(),
                    false,
                    "is not an IANA time zone",
                )
            })
        })
        .collect()
}

fn unknown_time_zones(
    value: &Value,
    is_time_zone: crate::config_schema::TimeZoneCheck<'_>,
) -> Vec<Issue> {
    value.get("anchors").map_or_else(Vec::new, |anchors| {
        unknown_time_zones_in(anchors, &["anchors".to_owned()], is_time_zone)
    })
}

/// An identity's own `identity.json`, with `allowAmbientCredential` defaulted to false.
///
/// # Errors
///
/// The issues found in the value.
pub fn identity_result(
    value: &Value,
    is_time_zone: crate::config_schema::TimeZoneCheck<'_>,
) -> Parsed {
    let zones = unknown_time_zones(value, is_time_zone);
    match read_as(&IDENTITY, value) {
        Ok(Value::Object(mut identity)) if zones.is_empty() => {
            identity
                .entry("allowAmbientCredential")
                .or_insert(Value::Bool(false));
            Ok(Value::Object(identity))
        }
        Ok(_) => Err(zones),
        Err(mut issues) => {
            issues.extend(zones);
            Err(issues)
        }
    }
}

/// The keys from the root of a document to a block that holds launch flags.
type Place = Vec<String>;

/// The places in a launch block that no shape can check: each proxy bypass entry's syntax, which is the proxy bypass rules', and the statusline, which its own layer check reads and may rewrite (a language written in a short tag is kept as the canonical one). Run over the value as given, so a place is reported whatever else is wrong with the document.
fn launch_checks(raw: &Value, places: &[Place]) -> (Vec<Issue>, Vec<(Place, Value)>) {
    let mut issues = Vec::new();
    let mut fixes = Vec::new();
    for place in places {
        let Some(launch) = place.iter().try_fold(raw, |at, key| match at {
            Value::Array(items) => key.parse::<usize>().ok().and_then(|index| items.get(index)),
            other => other.get(key),
        }) else {
            continue;
        };
        if let Some(entries) = launch.get("proxyBypass").and_then(Value::as_array) {
            for (position, entry) in entries.iter().enumerate() {
                if let Some((host, problem)) = entry.as_str().and_then(|host| {
                    crate::proxy_bypass::proxy_bypass_syntax_problem(host)
                        .map(|problem| (host, problem))
                }) {
                    let mut path = place.clone();
                    path.extend(["proxyBypass".to_owned(), position.to_string()]);
                    issues.push(Issue::new(path, false, format!("\"{host}\" {problem}")));
                }
            }
        }
        if let Some(statusline) = launch.get("statusline") {
            let mut at = place.clone();
            at.push("statusline".to_owned());
            match crate::statusline_settings::check_layer_rules_places(statusline) {
                Ok(checked) => fixes.push((at, checked)),
                Err(places) => issues.extend(places.into_iter().map(|inside| {
                    let mut path = at.clone();
                    path.extend(inside);
                    Issue::new(path, true, "is not valid in a statusline layer")
                })),
            }
        }
    }
    (issues, fixes)
}

/// `value` with `replacement` at the place the keys name, which exists because the shape accepted the document.
fn put(value: &mut Value, keys: &[String], replacement: Value) {
    let Some((first, rest)) = keys.split_first() else {
        *value = replacement;
        return;
    };
    let inner = match value {
        Value::Array(items) => first
            .parse::<usize>()
            .ok()
            .and_then(|index| items.get_mut(index)),
        other => other.get_mut(first),
    };
    if let Some(inner) = inner {
        put(inner, rest, replacement);
    }
}

/// A document read as its shape, with the launch checks and one more rule that only applies when no other part of the document was refused outright.
fn read_source(
    shape: &(Definitions, ShapeDef),
    raw: &Value,
    sources: &[Place],
    when_unrefused: Option<Issue>,
) -> Parsed {
    let launches: Vec<Place> = sources
        .iter()
        .map(|source| [source.as_slice(), &["launch".to_owned()]].concat())
        .collect();
    read_launched(
        shape,
        raw,
        sources,
        &launches,
        Extras {
            rules: when_unrefused.into_iter().collect(),
            ..Extras::default()
        },
    )
}

/// What runs over the value as given beside its shape: issues that are reported whatever else is wrong (`always`, the checks of a single field), issues that apply only when no part was refused outright (`rules`, the checks between fields), and the values a check rewrites (`fixes`, applied when the document is accepted).
#[derive(Default)]
struct Extras {
    always: Vec<Issue>,
    rules: Vec<Issue>,
    fixes: Vec<(Place, Value)>,
}

/// A document read as its shape, where `sources` are the places a block of the source members sits (whose `categories` is written with `all` expanded) and `launches` the places a launch block sits.
fn read_launched(
    shape: &(Definitions, ShapeDef),
    raw: &Value,
    sources: &[Place],
    launches: &[Place],
    extras: Extras,
) -> Parsed {
    let (mut issues, mut fixes) = launch_checks(raw, launches);
    issues.extend(extras.always);
    fixes.extend(extras.fixes);
    let when_unrefused = extras.rules;
    match read_as(shape, raw) {
        Ok(mut data) if issues.is_empty() && when_unrefused.is_empty() => {
            for (at, checked) in fixes {
                put(&mut data, &at, checked);
            }
            for source in sources {
                let mut at = source.clone();
                at.push("categories".to_owned());
                let expanded = at
                    .iter()
                    .try_fold(&data, |here, key| match here {
                        Value::Array(items) => {
                            key.parse::<usize>().ok().and_then(|index| items.get(index))
                        }
                        other => other.get(key),
                    })
                    .and_then(Value::as_object)
                    .map(expand_categories);
                if let Some(expanded) = expanded {
                    put(&mut data, &at, expanded);
                }
            }
            Ok(data)
        }
        Ok(_) => {
            issues.extend(when_unrefused);
            Err(issues)
        }
        Err(mut found) => {
            found.extend(issues);
            if found.iter().all(|issue| !issue.aborts) {
                found.extend(when_unrefused);
            }
            Err(found)
        }
    }
}

/// A configuration profile.
///
/// # Errors
///
/// The issues found in the value.
pub fn config_profile_result(value: &Value) -> Parsed {
    read_source(&CONFIG_PROFILE, value, &[Vec::new()], None)
}

/// The directory rules file.
///
/// # Errors
///
/// The issues found in the value.
pub fn directory_rules_result(value: &Value) -> Parsed {
    let rules = value
        .get("rules")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let sources: Vec<Place> = (0..rules)
        .map(|position| vec!["rules".to_owned(), position.to_string()])
        .collect();
    read_source(&DIRECTORY_RULES, value, &sources, None)
}

/// One rule of the directory rules file, read as the file reads each of its rules: the rule it parses to, or the places in it it is refused at.
///
/// # Errors
///
/// The issues found in the value, each at a path from the rule.
pub fn directory_rule_result(value: &Value) -> Parsed {
    let wrapped = Value::Object(
        [("rules".to_owned(), Value::Array(vec![value.clone()]))]
            .into_iter()
            .collect(),
    );
    match directory_rules_result(&wrapped) {
        Ok(parsed) => Ok(parsed
            .get("rules")
            .and_then(|rules| rules.get(0))
            .cloned()
            .unwrap_or(Value::Null)),
        Err(issues) => Err(issues
            .into_iter()
            .map(|mut issue| {
                issue.path.drain(..issue.path.len().min(2));
                issue
            })
            .collect()),
    }
}

/// A project's portable configuration file: it cannot set the statusline's extra command, which would run a program from a file anyone who clones the project controls.
///
/// # Errors
///
/// The issues found in the value.
pub fn portable_config_result(value: &Value) -> Parsed {
    let runs_a_program = value
        .get("launch")
        .and_then(|launch| launch.get("statusline"))
        .and_then(|statusline| statusline.get("extra"))
        .is_some();
    let extra = runs_a_program.then(|| {
        Issue::new(
            ["launch", "statusline", "extra"]
                .map(str::to_owned)
                .to_vec(),
            false,
            "runs a program, which a project file may not set",
        )
    });
    read_source(&PORTABLE_CONFIG, value, &[Vec::new()], extra)
}

/// Launch flags as the global configuration writes them, checked as a configuration profile's are.
///
/// # Errors
///
/// The issues found in the value.
pub fn launch_result(value: &Value) -> Parsed {
    read_launched(&LAUNCH, value, &[], &[Vec::new()], Extras::default())
}

/// The rules a global configuration adds beside its shape, each an issue at the field it is about, which apply only when no part of the document was refused outright: a pool that compacts must resume and a utilisation needs compacting, a pool names an identity once, and a rollout channel allows only the options built for it.
fn global_rules(raw: &Value) -> Vec<Issue> {
    let at = |keys: &[&str], message: &str| {
        Issue::new(
            keys.iter().map(|key| (*key).to_owned()).collect(),
            false,
            message,
        )
    };
    let on = |value: &Value, name: &str| value.get(name).and_then(Value::as_bool) == Some(true);
    let mut broken = Vec::new();
    if let Some(pools) = raw.get("pools").and_then(Value::as_object) {
        for (name, pool) in pools {
            if on(pool, "compactBeforeLimit") && !on(pool, "resumeOnLimit") {
                broken.push(at(
                    &["pools", name, "compactBeforeLimit"],
                    "compactBeforeLimit needs resumeOnLimit, since a session that is not moved has no cold cache to avoid",
                ));
            }
            if pool.get("compactAtUtilisation").is_some() && !on(pool, "compactBeforeLimit") {
                broken.push(at(
                    &["pools", name, "compactAtUtilisation"],
                    "compactAtUtilisation needs compactBeforeLimit",
                ));
            }
            let names: Vec<&str> = pool
                .get("identities")
                .and_then(Value::as_array)
                .map(|members| {
                    members
                        .iter()
                        .filter_map(|entry| {
                            entry
                                .as_str()
                                .or_else(|| entry.get("identity").and_then(Value::as_str))
                        })
                        .collect()
                })
                .unwrap_or_default();
            if names
                .iter()
                .enumerate()
                .any(|(position, name)| names[..position].contains(name))
            {
                broken.push(at(
                    &["pools", name, "identities"],
                    "pool members must be unique",
                ));
            }
        }
    }
    if let Some(headroom) = raw.get("headroom") {
        let channel = headroom
            .get("rolloutChannel")
            .and_then(Value::as_str)
            .unwrap_or("");
        if on(headroom, "interceptToolResults") && !["canary", "dev"].contains(&channel) {
            broken.push(at(
                &["headroom", "interceptToolResults"],
                "interceptToolResults needs rolloutChannel canary or dev",
            ));
        }
        if on(headroom, "readMaturation") && !["beta", "dev"].contains(&channel) {
            broken.push(at(
                &["headroom", "readMaturation"],
                "readMaturation needs rolloutChannel beta or dev",
            ));
        }
    }
    broken
}

/// The global configuration file.
///
/// # Errors
///
/// The issues found in the value.
pub fn global_config_result(
    value: &Value,
    is_time_zone: crate::config_schema::TimeZoneCheck<'_>,
) -> Parsed {
    let zones: Vec<Issue> = value
        .get("jobs")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .flat_map(|(name, job)| {
            job.get("trigger")
                .and_then(|trigger| trigger.get("at"))
                .map_or_else(Vec::new, |anchors| {
                    unknown_time_zones_in(
                        anchors,
                        &[
                            "jobs".to_owned(),
                            name.clone(),
                            "trigger".to_owned(),
                            "at".to_owned(),
                        ],
                        is_time_zone,
                    )
                })
        })
        .collect();
    read_launched(
        &GLOBAL_CONFIG,
        value,
        &[Vec::new()],
        &[vec!["launch".to_owned()]],
        Extras {
            always: zones,
            rules: global_rules(value),
            fixes: Vec::new(),
        },
    )
}

/// Where each URL of a provider sits, and whether it must be an http URL.
const PROVIDER_URLS: [(&[&str], bool); 3] = [
    (&["baseUrl"], true),
    (&["catalogue", "url"], false),
    (&["antigravity", "cloud", "endpoint"], false),
];

/// What the host's URL parser decides about each URL of a provider, and the text each is kept as: with the white space at either end and the tabs and line breaks inside removed. A URL that does not parse, or a base URL that is not http or https or names port zero, is an issue at its field.
fn provider_urls(
    raw: &Value,
    parse_url: crate::config_parse::UrlParser<'_>,
) -> (Vec<Issue>, Vec<(Place, Value)>) {
    let mut issues = Vec::new();
    let mut fixes = Vec::new();
    for (keys, must_be_http) in PROVIDER_URLS {
        let Some(text) = keys
            .iter()
            .try_fold(raw, |at, key| at.get(*key))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let path: Place = keys.iter().map(|key| (*key).to_owned()).collect();
        let trimmed = text.trim_matches(crate::sanitise::is_js_space);
        match parse_url(trimmed) {
            None => issues.push(Issue::new(path, false, "is not a URL")),
            Some(url) if must_be_http && !matches!(url.scheme.as_str(), "http" | "https") => {
                issues.push(Issue::new(
                    path,
                    false,
                    format!(
                        "a provider's base URL must be an http or https URL, not {}",
                        url.scheme
                    ),
                ));
            }
            Some(url) if must_be_http && url.port == "0" => {
                issues.push(Issue::new(
                    path,
                    false,
                    "a provider's base URL must not name port 0, which nothing listens on: give the port the endpoint serves",
                ));
            }
            Some(_) => fixes.push((
                path,
                Value::String(
                    trimmed
                        .chars()
                        .filter(|character| !matches!(character, '\t' | '\n' | '\r'))
                        .collect(),
                ),
            )),
        }
    }
    (issues, fixes)
}

/// The variables a provider's environment may not set, since the launcher sets and clears them itself.
const RESERVED_PROVIDER_ENV_KEYS: [&str; 3] = [
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// The variables that name a model.
const MODEL_ENV_VARIABLES: [&str; 6] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];

/// The rules a provider adds beside its shape, each an issue at the field it is about, which apply only when no part of the document was refused outright: the environment names no reserved variable and no model that does not exist, and no model is listed twice in the picker.
fn provider_rules(raw: &Value) -> Vec<Issue> {
    let at = |key: &str, message: &str| Issue::new(vec![key.to_owned()], false, message);
    let mut broken = Vec::new();
    if let Some(env) = raw.get("env").and_then(Value::as_object) {
        let reserved = env
            .keys()
            .any(|key| RESERVED_PROVIDER_ENV_KEYS.contains(&key.as_str()));
        let names_nothing = MODEL_ENV_VARIABLES.iter().any(|key| {
            env.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|model| !model.is_empty() && !crate::models::names_a_model(model))
        });
        if reserved {
            broken.push(at(
                "env",
                &format!(
                    "env may not set {}: the credential block's target sets one and agent-shim removes the others",
                    RESERVED_PROVIDER_ENV_KEYS.join(", ")
                ),
            ));
        }
        if names_nothing {
            broken.push(at(
                "env",
                &format!(
                    "env may not set {} to a context marker or whitespace alone: a model variable names a model, or is empty to leave the tier unset",
                    MODEL_ENV_VARIABLES.join(", ")
                ),
            ));
        }
    }
    if let Some(models) = raw.get("pickerModels").and_then(Value::as_array) {
        let names: Vec<&Value> = models
            .iter()
            .filter_map(|entry| entry.get("model"))
            .collect();
        if names
            .iter()
            .enumerate()
            .any(|(position, name)| names[..position].contains(name))
        {
            broken.push(at(
                "pickerModels",
                "pickerModels names a model more than once",
            ));
        }
    }
    broken
}

/// A provider: the shape its `kind` names, an http provider when it names none.
///
/// # Errors
///
/// The issues found in the value.
pub fn provider_result(value: &Value, parse_url: crate::config_parse::UrlParser<'_>) -> Parsed {
    let Some(object) = value.as_object() else {
        return Err(vec![Issue::new(Vec::new(), true, "is not an object")]);
    };
    let shape = match object.get("kind").map(Value::as_str) {
        None | Some(Some("http")) => &HTTP_PROVIDER,
        Some(Some("codex")) => &CODEX_PROVIDER,
        Some(Some("antigravity")) => &ANTIGRAVITY_PROVIDER,
        Some(Some("router")) => &ROUTER_PROVIDER,
        Some(_) => {
            return Err(vec![Issue::new(
                vec!["kind".to_owned()],
                true,
                "is not a provider kind",
            )]);
        }
    };
    let (always, fixes) = provider_urls(value, parse_url);
    read_launched(
        shape,
        value,
        &[],
        &[],
        Extras {
            always,
            rules: provider_rules(value),
            fixes,
        },
    )
}

/// The classification of the Claude directory's entries into categories: the value it parses to, or the places it is refused at.
///
/// # Errors
///
/// The issues found in the value.
pub fn category_classification_result(value: &Value) -> Parsed {
    read_as(&CATEGORY_CLASSIFICATION, value)
}

/// The local overlay of that classification.
///
/// # Errors
///
/// The issues found in the value.
pub fn category_classification_overlay_result(value: &Value) -> Parsed {
    read_as(&CATEGORY_CLASSIFICATION_OVERLAY, value)
}

/// The settings of one statusline layer: the value it parses to, with the canonical language, or the places it is refused at.
///
/// # Errors
///
/// The issues found in the value.
pub fn statusline_layer_result(value: &Value) -> Parsed {
    crate::statusline_settings::check_layer_issues(value).map_err(|problems| {
        problems
            .into_iter()
            .map(|(path, message)| Issue::new(path, true, message))
            .collect()
    })
}

/// The settings of one statusline resolution, every one decided: the value, or the places it is refused at.
///
/// # Errors
///
/// The issues found in the value.
pub fn statusline_resolved_result(value: &Value) -> Parsed {
    crate::statusline_settings::check_resolved_issues(value).map_err(|problems| {
        problems
            .into_iter()
            .map(|(path, message)| Issue::new(path, true, message))
            .collect()
    })
}

#[cfg(test)]
mod pattern_constants {
    use trilean_json_shape::{SchemaOptions, schema_of};

    use super::*;
    use crate::names::MAX_NAME_BYTES;

    fn written<T: Shape>(name: &str) -> String {
        schema_of::<T>(name, &SchemaOptions::default()).to_string()
    }

    /// A pattern attribute takes a literal, so the numbers in the name shapes are written out, and these tests hold them to the constant they follow.
    #[test]
    fn a_name_pattern_counts_as_far_as_the_longest_name() {
        let rest = MAX_NAME_BYTES - 1;
        for schema in [
            written::<FileName>("FileName"),
            written::<IdentitySelector>("IdentitySelector"),
        ] {
            assert!(schema.contains(&format!("{{0,{rest}}}")), "{schema}");
        }
    }

    #[test]
    fn a_name_is_limited_to_the_longest_name_in_bytes_or_units() {
        let limit = format!("\"maxLength\":{MAX_NAME_BYTES}");
        for schema in [
            written::<StoredName>("StoredName"),
            written::<IdentityLabel>("IdentityLabel"),
        ] {
            assert!(schema.contains(&limit), "{schema}");
        }
    }

    /// The entries of a source are keyed as the entries root is, which is written once as a literal and once from its parts.
    #[test]
    fn a_source_keys_its_entries_as_the_entries_root_does() {
        let key = format!(
            "^(?:secret|runtime|history|knowledge|settings)/[^/{WHITESPACE}](?:.*[^{WHITESPACE}])?$"
        );
        let schema = written::<SourceBase>("SourceBase");
        let quoted = serde_json::to_string(&key).expect("a pattern is text");
        assert!(schema.contains(&quoted), "{schema}");
    }
}
