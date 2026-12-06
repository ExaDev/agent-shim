//! The model-name grammar that routes a request by what it names rather than by a model: `auto/[<kind>:]<word>[/<class-or-model>]`. The word names a configuration profile, an identity, a pool, a provider or a model family, the optional kind prefix says which when the word names more than one, and the rest is a Claude tier or an exact model. The expansion turns a selector into one name the door already routes, against the live state the ports read.

use crate::canonical_json::write_string;
use crate::models::{CLAUDE_TIERS, without_context_marker};

/// The prefix a selector carries.
pub const SELECTOR_PREFIX: &str = "auto/";

/// The name of the route an Anthropic login is served on.
pub const ANTHROPIC_ROUTE_NAME: &str = "anthropic";

/// The prefix a family name carries as a member.
const FAMILY_PREFIX: &str = "family:";

/// The kinds of thing a selector names, in the order a refusal lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Profile,
    Identity,
    Pool,
    Provider,
    Family,
}

const KINDS: [Kind; 5] = [
    Kind::Profile,
    Kind::Identity,
    Kind::Pool,
    Kind::Provider,
    Kind::Family,
];

impl Kind {
    /// The word a prefix and a message spell it as.
    pub fn word(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Identity => "identity",
            Self::Pool => "pool",
            Self::Provider => "provider",
            Self::Family => "family",
        }
    }

    /// How the kind is named in a message.
    fn noun(self) -> &'static str {
        match self {
            Self::Profile => "configuration profile",
            Self::Identity => "identity",
            Self::Pool => "pool",
            Self::Provider => "provider",
            Self::Family => "model family",
        }
    }
}

/// What follows the selector: nothing, a Claude tier, or an exact model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    None,
    Class(&'static str),
    Model(String),
}

/// A parsed selector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selector {
    pub kind: Option<Kind>,
    pub name: String,
    pub target: Target,
}

/// What a lookup of one name in one namespace found.
pub enum Lookup<T> {
    Absent,
    Found(T),
    /// The entry exists and cannot be used; the reason names it.
    Invalid(String),
}

/// The live state a selector is expanded against. A refusal is the text a request is answered with.
pub trait SelectorPorts {
    /// A configuration profile by name, with the provider its `launch` names.
    fn profile(&self, name: &str) -> Lookup<Option<String>>;
    /// An identity by name, with the provider its own file declares.
    fn identity(&self, name: &str) -> Lookup<Option<String>>;
    fn pool(&self, name: &str) -> Lookup<()>;
    /// The identity a pool's ranking picks right now, or why it picks none.
    fn pool_pick(&self, name: &str) -> Result<String, String>;
    fn provider(&self, name: &str) -> Lookup<()>;
    /// The name a provider serves a target under, or why it cannot.
    fn provider_target(&self, provider: &str, target: &Target) -> Result<String, String>;
    fn family(&self, key: &str) -> bool;
    /// Whether the identity holds the login the session runs on, or why that cannot be told.
    fn same_login(&self, identity: &str, session_identity_id: &str) -> Result<bool, String>;
    /// The Claude model id the session last sent for a tier.
    fn claude_name_of(&self, tier: &str) -> Option<String>;
    /// The provider of the route the session itself chose, or nothing on the Anthropic route.
    fn route_provider(&self) -> Option<String>;
}

/// A name the door routes by, and whether it is on the Anthropic route of the session's own login.
struct Routed {
    name: String,
    on_anthropic: bool,
}

/// What `expand_selector_name` made of a model name.
#[derive(Debug, PartialEq, Eq)]
pub enum Expansion {
    /// The name is not the selector grammar.
    NotSelector,
    /// The name cannot be routed; the text answers the request.
    Refusal(String),
    Expanded {
        name: String,
        /// The kind the selector named, or `class` for a class alone.
        kind: &'static str,
        selector: Selector,
        on_anthropic: bool,
    },
}

/// The result of parsing a name as the grammar.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    NotSelector,
    Refusal(String),
    Selector(Selector),
}

fn json_text(text: &str) -> String {
    let mut out = String::new();
    write_string(text, &mut out);
    out
}

fn grammar() -> String {
    format!("{SELECTOR_PREFIX}<selector>[/<class>]")
}

fn kind_of(word: &str) -> (Option<Kind>, &str) {
    match word.find(':') {
        None => (None, word),
        Some(colon) => match KINDS.iter().find(|kind| kind.word() == &word[..colon]) {
            Some(kind) => (Some(*kind), &word[colon + 1..]),
            None => (None, word),
        },
    }
}

fn target_of(rest: Option<&str>) -> Target {
    let Some(rest) = rest else {
        return Target::None;
    };
    let lower = rest.to_lowercase();
    match CLAUDE_TIERS.iter().find(|tier| **tier == lower) {
        Some(tier) => Target::Class(tier),
        None => Target::Model(rest.to_owned()),
    }
}

/// Parses `model` as the selector grammar: not the grammar when it does not start `auto/` once its context marker is off, a refusal when it starts so but names no selector or ends in an empty target, else the parts.
pub fn parse_selector_name(model: &str) -> Parsed {
    let bare = without_context_marker(model);
    let Some(after_prefix) = bare.strip_prefix(SELECTOR_PREFIX) else {
        return Parsed::NotSelector;
    };
    let (word, rest) = match after_prefix.find('/') {
        None => (after_prefix, None),
        Some(slash) => (&after_prefix[..slash], Some(&after_prefix[slash + 1..])),
    };
    let (kind, name) = kind_of(word);
    if name.is_empty() {
        return Parsed::Refusal(format!(
            "the model name {} names no selector: write {}, where the selector is a configuration profile, an identity, a pool, a provider or a model family",
            json_text(model),
            grammar()
        ));
    }
    if rest == Some("") {
        return Parsed::Refusal(format!(
            "the model name {} ends in an empty class: write {}, where the class is fable, opus, sonnet or haiku or an exact model, or leave the class off",
            json_text(model),
            grammar()
        ));
    }
    Parsed::Selector(Selector {
        kind,
        name: name.to_owned(),
        target: target_of(rest),
    })
}

fn look_up(ports: &dyn SelectorPorts, kind: Kind, name: &str) -> &'static str {
    match kind {
        Kind::Profile => state_of(&ports.profile(name)),
        Kind::Identity => state_of(&ports.identity(name)),
        Kind::Pool => state_of(&ports.pool(name)),
        Kind::Provider => state_of(&ports.provider(name)),
        Kind::Family => {
            if ports.family(name) {
                "found"
            } else {
                "absent"
            }
        }
    }
}

fn state_of<T>(lookup: &Lookup<T>) -> &'static str {
    match lookup {
        Lookup::Absent => "absent",
        Lookup::Found(_) => "found",
        Lookup::Invalid(_) => "invalid",
    }
}

fn spelling(kind: Kind, name: &str, rest: Option<&str>) -> String {
    format!(
        "{SELECTOR_PREFIX}{}:{name}{}",
        kind.word(),
        rest.map_or_else(String::new, |rest| format!("/{rest}"))
    )
}

fn rest_of(target: &Target) -> Option<&str> {
    match target {
        Target::None => None,
        Target::Class(tier) => Some(tier),
        Target::Model(model) => Some(model),
    }
}

fn candidates_for(ports: &dyn SelectorPorts, selector: &Selector) -> Vec<Kind> {
    match selector.kind {
        None => KINDS
            .into_iter()
            .filter(|kind| look_up(ports, *kind, &selector.name) != "absent")
            .collect(),
        Some(kind) => vec![kind],
    }
}

fn on_anthropic(
    ports: &dyn SelectorPorts,
    target: &Target,
    what: &str,
    asked: &str,
    written: &str,
) -> Result<Routed, String> {
    match target {
        Target::Model(model) => Ok(Routed {
            name: format!("anthropic/{model}"),
            on_anthropic: true,
        }),
        Target::Class(tier) => match ports.claude_name_of(tier) {
            None => {
                let hint = if matches!(ports.provider(ANTHROPIC_ROUTE_NAME), Lookup::Absent) {
                    format!(", or name the exact model as {ANTHROPIC_ROUTE_NAME}/<model>")
                } else {
                    String::new()
                };
                Err(format!(
                    "{asked} selects {what} on the Anthropic route, and this session has sent no {tier} request the door has seen, so it cannot tell which model the class means there: choose it once with /model {tier}{hint}"
                ))
            }
            Some(seen) => Ok(Routed {
                name: format!("anthropic/{seen}"),
                on_anthropic: true,
            }),
        },
        Target::None => Err(format!(
            "{asked} selects {what}, which runs on the Anthropic route, where a selector needs a class or an exact model: write {written}/<class> or {written}/<model>"
        )),
    }
}

fn expand_identity(
    ports: &dyn SelectorPorts,
    identity: &str,
    target: &Target,
    session_identity_id: Option<&str>,
    asked: &str,
    via: &str,
) -> Result<Routed, String> {
    let provider = match ports.identity(identity) {
        Lookup::Invalid(reason) => return Err(reason),
        Lookup::Absent => {
            return Err(format!(
                "{asked} {via}identity \"{identity}\", which does not exist"
            ));
        }
        Lookup::Found(provider) => provider,
    };
    if let Some(provider) = provider {
        return ports.provider_target(&provider, target).map(|name| Routed {
            name,
            on_anthropic: false,
        });
    }
    let same = match session_identity_id {
        None => false,
        Some(id) => ports.same_login(identity, id)?,
    };
    if same {
        return on_anthropic(
            ports,
            target,
            &format!("identity \"{identity}\", the login this session already runs on"),
            asked,
            &format!("{SELECTOR_PREFIX}{identity}"),
        );
    }
    match target {
        Target::None => Err(format!(
            "{asked} {via}identity \"{identity}\", another login, which only a relaunch under it can serve: name the class or model to resume with, as {SELECTOR_PREFIX}{identity}/<class>"
        )),
        Target::Class(tier) => Ok(Routed {
            name: format!("acct:{identity}/{tier}"),
            on_anthropic: false,
        }),
        Target::Model(model) => Ok(Routed {
            name: format!("acct:{identity}/{model}"),
            on_anthropic: false,
        }),
    }
}

fn absent(kind: Kind, name: &str, asked: &str) -> String {
    format!(
        "{asked} names no {noun}: no {noun} is called {}",
        json_text(name),
        noun = kind.noun()
    )
}

fn expand_kind(
    ports: &dyn SelectorPorts,
    kind: Kind,
    selector: &Selector,
    session_identity_id: Option<&str>,
    asked: &str,
) -> Result<Routed, String> {
    let Selector { name, target, .. } = selector;
    let plain = |name: String| Routed {
        name,
        on_anthropic: false,
    };
    match kind {
        Kind::Profile => match ports.profile(name) {
            Lookup::Invalid(reason) => Err(reason),
            Lookup::Absent => Err(absent(kind, name, asked)),
            Lookup::Found(None) => on_anthropic(
                ports,
                target,
                &format!("the configuration profile \"{name}\""),
                asked,
                &format!(
                    "{SELECTOR_PREFIX}{}{name}",
                    selector
                        .kind
                        .map_or_else(String::new, |kind| format!("{}:", kind.word()))
                ),
            ),
            Lookup::Found(Some(provider)) => ports.provider_target(&provider, target).map(plain),
        },
        Kind::Provider => match ports.provider(name) {
            Lookup::Invalid(reason) => Err(reason),
            Lookup::Absent => Err(absent(kind, name, asked)),
            Lookup::Found(()) => ports.provider_target(name, target).map(plain),
        },
        Kind::Family => {
            if !ports.family(name) {
                return Err(absent(kind, name, asked));
            }
            if *target == Target::None {
                Ok(plain(format!("{FAMILY_PREFIX}{name}")))
            } else {
                Err(format!(
                    "{asked} selects the model family \"{name}\", which is one model and takes no class or model: write {SELECTOR_PREFIX}{name}"
                ))
            }
        }
        Kind::Identity => match ports.identity(name) {
            Lookup::Invalid(reason) => Err(reason),
            Lookup::Absent => Err(absent(kind, name, asked)),
            Lookup::Found(_) => {
                expand_identity(ports, name, target, session_identity_id, asked, "selects ")
            }
        },
        Kind::Pool => match ports.pool(name) {
            Lookup::Invalid(reason) => Err(reason),
            Lookup::Absent => Err(absent(kind, name, asked)),
            Lookup::Found(()) => {
                let identity = ports.pool_pick(name)?;
                expand_identity(
                    ports,
                    &identity,
                    target,
                    session_identity_id,
                    asked,
                    &format!("selects pool \"{name}\", whose ranking picks "),
                )
            }
        },
    }
}

/// Expands `model` when it is the selector grammar: not the grammar, a refusal naming the cause and the next step when it cannot be routed, else the one name the door routes it by. An unprefixed word is looked up in every namespace, and a word found in more than one is refused naming each with the prefixed spelling of each.
pub fn expand_selector_name(
    model: &str,
    ports: &dyn SelectorPorts,
    session_identity_id: Option<&str>,
) -> Expansion {
    let selector = match parse_selector_name(model) {
        Parsed::NotSelector => return Expansion::NotSelector,
        Parsed::Refusal(text) => return Expansion::Refusal(text),
        Parsed::Selector(selector) => selector,
    };
    let asked = json_text(&without_context_marker(model));
    let candidates = candidates_for(ports, &selector);
    let alone = (selector.kind.is_none() && selector.target == Target::None)
        .then(|| {
            let lower = selector.name.to_lowercase();
            CLAUDE_TIERS.iter().find(|tier| **tier == lower).copied()
        })
        .flatten();
    let only = candidates.first().copied();
    if let (Some(alone), None) = (alone, only) {
        let target = Target::Class(alone);
        let routed = match ports.route_provider() {
            None => on_anthropic(
                ports,
                &target,
                &format!("the {alone} class of the session's route"),
                &asked,
                &SELECTOR_PREFIX[..SELECTOR_PREFIX.len() - 1],
            ),
            Some(provider) => ports
                .provider_target(&provider, &target)
                .map(|name| Routed {
                    name,
                    on_anthropic: false,
                }),
        };
        return match routed {
            Err(text) => Expansion::Refusal(text),
            Ok(routed) => Expansion::Expanded {
                name: routed.name,
                kind: "class",
                selector,
                on_anthropic: routed.on_anthropic,
            },
        };
    }
    let Some(only) = only else {
        return Expansion::Refusal(format!(
            "{asked} names nothing: no configuration profile, identity, pool, provider or model family is called {}",
            json_text(&selector.name)
        ));
    };
    if candidates.len() > 1 {
        let named: Vec<String> = candidates
            .iter()
            .map(|kind| format!("a {}", kind.noun()))
            .collect();
        let spellings: Vec<String> = candidates
            .iter()
            .map(|kind| spelling(*kind, &selector.name, rest_of(&selector.target)))
            .collect();
        return Expansion::Refusal(format!(
            "{} is ambiguous: it names {}; say which with {}",
            json_text(&selector.name),
            named.join(", "),
            spellings.join(", ")
        ));
    }
    if let Some(alone) = alone {
        return Expansion::Refusal(format!(
            "{} is ambiguous: it names a {} and the {alone} class of the session's route; say which with {}, or choose the class with /model {alone}",
            json_text(&selector.name),
            only.noun(),
            spelling(only, &selector.name, None)
        ));
    }
    match expand_kind(ports, only, &selector, session_identity_id, &asked) {
        Err(text) => Expansion::Refusal(text),
        Ok(routed) => Expansion::Expanded {
            name: routed.name,
            kind: only.word(),
            selector,
            on_anthropic: routed.on_anthropic,
        },
    }
}
