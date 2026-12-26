//! What stock claude-hud (jarrodwatts/claude-hud) lets a person configure and draw, read from its `src/config.ts` and compared with what agent-shim's statusline accounts for.
//!
//! Usage: `agent-shim-dev claude-hud-inventory <claude-hud checkout> [--check]` prints the checkout's inventory as JSON, or with `--check` lists what differs from the inventory held here, so a project that gains or drops a setting is noticed.

use std::process::ExitCode;

use serde_json::{Value, json};

use crate::js;

const USAGE: &str = "usage: agent-shim-dev claude-hud-inventory <claude-hud checkout> [--check]";

// The held inventory, read from claude-hud at commit 939eb66.

/// Every leaf setting of `DEFAULT_CONFIG` by dotted path.
const SETTINGS: [&str; 96] = [
    "language",
    "lineLayout",
    "showSeparators",
    "pathLevels",
    "maxWidth",
    "forceMaxWidth",
    "elementOrder",
    "projectLineOrder",
    "gitStatus.enabled",
    "gitStatus.showDirty",
    "gitStatus.showAheadBehind",
    "gitStatus.showFileStats",
    "gitStatus.branchOverflow",
    "gitStatus.pushWarningThreshold",
    "gitStatus.pushCriticalThreshold",
    "jjStatus.enabled",
    "jjStatus.showDirty",
    "jjStatus.showConflicts",
    "display.showModel",
    "display.showProject",
    "display.showAddedDirs",
    "display.addedDirsLayout",
    "display.showContextBar",
    "display.contextValue",
    "display.showConfigCounts",
    "display.showCost",
    "display.showRoutedCost",
    "display.showDailyCost",
    "display.showDuration",
    "display.showSpeed",
    "display.showTokenBreakdown",
    "display.showUsage",
    "display.usageValue",
    "display.usageBarEnabled",
    "display.showResetLabel",
    "display.usageCompact",
    "display.showModelScopedUsage",
    "display.showTools",
    "display.showSkills",
    "display.showMcp",
    "display.toolNameMaxLength",
    "display.toolsMaxVisible",
    "display.showAgents",
    "display.showTodos",
    "display.showSessionName",
    "display.showAuth",
    "display.showAuthUser",
    "display.authUserLength",
    "display.showClaudeCodeVersion",
    "display.showEffortLevel",
    "display.effortFormat",
    "display.showMemoryUsage",
    "display.showPromptCache",
    "display.promptCacheTtlSeconds",
    "display.showSessionTokens",
    "display.showOutputStyle",
    "display.showSessionStartDate",
    "display.showLastResponseAt",
    "display.showCompactions",
    "display.mergeGroups",
    "display.rightAlign",
    "display.autocompactBuffer",
    "display.contextWarningThreshold",
    "display.contextCriticalThreshold",
    "display.usageThreshold",
    "display.sevenDayThreshold",
    "display.environmentThreshold",
    "display.externalUsagePath",
    "display.externalUsageWritePath",
    "display.externalUsageFreshnessMs",
    "display.modelFormat",
    "display.modelOverride",
    "display.modelSource",
    "display.showProvider",
    "display.providerName",
    "display.customLine",
    "display.customLinePosition",
    "display.timeFormat",
    "display.hourCycle",
    "display.showClockSeconds",
    "display.showAdvisor",
    "display.advisorOverride",
    "display.autoCompactWindow",
    "colors.context",
    "colors.usage",
    "colors.warning",
    "colors.usageWarning",
    "colors.critical",
    "colors.model",
    "colors.project",
    "colors.git",
    "colors.gitBranch",
    "colors.label",
    "colors.custom",
    "colors.barFilled",
    "colors.barEmpty",
];

/// The members of the `HudElement` union: the lines `elementOrder` arranges.
const ELEMENTS: [&str; 13] = [
    "project",
    "addedDirs",
    "context",
    "usage",
    "promptCache",
    "memory",
    "environment",
    "tools",
    "skills",
    "mcp",
    "agents",
    "todos",
    "sessionTime",
];

/// The members of the `FirstLineSegment` union: the segments `projectLineOrder` arranges.
const FIRST_LINE_SEGMENTS: [&str; 10] = [
    "model",
    "project",
    "advisor",
    "sessionName",
    "version",
    "extra",
    "duration",
    "cost",
    "speed",
    "auth",
];

/// An inventory read from a checkout.
#[derive(Debug, PartialEq, Eq)]
pub struct Inventory {
    /// Every leaf setting of `DEFAULT_CONFIG` by dotted path (`display.showModel`, `gitStatus.enabled`); a list or a scalar is a leaf, a nested object is walked.
    pub settings: Vec<String>,
    pub elements: Vec<String>,
    pub first_line_segments: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    /// The value of a string literal.
    Text(String),
    Punct(char),
    /// A number, a template or a regular expression: nothing here reads inside one.
    Other,
}

impl Token {
    fn is(&self, punct: char) -> bool {
        *self == Self::Punct(punct)
    }

    fn opens(&self) -> bool {
        matches!(self, Self::Punct('(' | '[' | '{'))
    }

    fn closes(&self) -> bool {
        matches!(self, Self::Punct(')' | ']' | '}'))
    }
}

struct Lexer<'a> {
    rest: std::iter::Peekable<std::str::Chars<'a>>,
    tokens: Vec<Token>,
}

impl Lexer<'_> {
    /// The characters up to an unescaped `end`, escapes resolved to the escaped character.
    fn quoted(&mut self, end: char) -> Result<String, String> {
        let mut text = String::new();
        loop {
            match self.rest.next() {
                Some(character) if character == end => return Ok(text),
                Some('\\') => text.extend(self.rest.next()),
                Some(character) => text.push(character),
                None => {
                    return Err(format!(
                        "claude-hud's config.ts ends inside a {end} literal"
                    ));
                }
            }
        }
    }

    /// A template literal, whose substitutions are read as code so their braces and back quotes do not end it.
    fn template(&mut self) -> Result<(), String> {
        loop {
            match self.rest.next() {
                Some('`') => return Ok(()),
                Some('\\') => {
                    self.rest.next();
                }
                Some('$') if self.rest.next_if_eq(&'{').is_some() => {
                    let kept = self.tokens.len();
                    self.code(true)?;
                    self.tokens.truncate(kept);
                }
                Some(_) => {}
                None => return Err("claude-hud's config.ts ends inside a template".to_owned()),
            }
        }
    }

    /// Whether a `/` here starts a regular expression rather than dividing.
    fn expects_value(&self) -> bool {
        match self.tokens.last() {
            None => true,
            Some(Token::Punct(punct)) => !matches!(punct, ')' | ']' | '}'),
            Some(Token::Word(word)) => matches!(word.as_str(), "return" | "typeof" | "case"),
            Some(Token::Text(_) | Token::Other) => false,
        }
    }

    fn comment_or_slash(&mut self) -> Result<(), String> {
        if self.rest.next_if_eq(&'/').is_some() {
            while self.rest.next_if(|&c| c != '\n').is_some() {}
        } else if self.rest.next_if_eq(&'*').is_some() {
            let mut previous = ' ';
            loop {
                let Some(character) = self.rest.next() else {
                    return Err("claude-hud's config.ts ends inside a comment".to_owned());
                };
                if previous == '*' && character == '/' {
                    break;
                }
                previous = character;
            }
        } else if self.expects_value() {
            let mut class = false;
            loop {
                match self.rest.next() {
                    Some('\\') => {
                        self.rest.next();
                    }
                    Some('[') => class = true,
                    Some(']') => class = false,
                    Some('/') if !class => break,
                    Some('\n') | None => {
                        return Err(
                            "claude-hud's config.ts has an unfinished regular expression"
                                .to_owned(),
                        );
                    }
                    Some(_) => {}
                }
            }
            self.tokens.push(Token::Other);
        } else {
            self.tokens.push(Token::Punct('/'));
        }
        Ok(())
    }

    /// Reads tokens to the end of the source, or inside a template substitution to the brace that closes it.
    fn code(&mut self, substitution: bool) -> Result<(), String> {
        let mut depth = 0usize;
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        while let Some(character) = self.rest.next() {
            match character {
                c if c.is_whitespace() => {}
                '\'' | '"' => {
                    let text = self.quoted(character)?;
                    self.tokens.push(Token::Text(text));
                }
                '`' => {
                    self.template()?;
                    self.tokens.push(Token::Other);
                }
                '/' => self.comment_or_slash()?,
                c if word(c) => {
                    let mut text = c.to_string();
                    while let Some(next) = self.rest.next_if(|&n| word(n)) {
                        text.push(next);
                    }
                    self.tokens.push(if c.is_ascii_digit() {
                        Token::Other
                    } else {
                        Token::Word(text)
                    });
                }
                '{' => {
                    depth += 1;
                    self.tokens.push(Token::Punct('{'));
                }
                '}' if substitution && depth == 0 => return Ok(()),
                '}' => {
                    depth = depth.saturating_sub(1);
                    self.tokens.push(Token::Punct('}'));
                }
                other => self.tokens.push(Token::Punct(other)),
            }
        }
        if substitution {
            return Err("claude-hud's config.ts ends inside a template".to_owned());
        }
        Ok(())
    }
}

fn tokens(source: &str) -> Result<Vec<Token>, String> {
    let mut lexer = Lexer {
        rest: source.chars().peekable(),
        tokens: Vec::new(),
    };
    lexer.code(false)?;
    Ok(lexer.tokens)
}

/// The index of the first token at or after `from`, outside any brackets opened from there, that `stop` accepts; the length when there is none. A closing bracket that was not opened from `from` is offered to `stop` too.
fn skip_to(tokens: &[Token], from: usize, stop: impl Fn(&Token) -> bool) -> usize {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate().skip(from) {
        if depth == 0 && stop(token) {
            return at;
        }
        if token.opens() {
            depth += 1;
        } else if token.closes() {
            depth = depth.saturating_sub(1);
        }
    }
    tokens.len()
}

/// The positions of the top-level statements' `keyword name` pairs.
fn declaration(tokens: &[Token], keywords: &[&str], name: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate() {
        if token.opens() {
            depth += 1;
        } else if token.closes() {
            depth = depth.saturating_sub(1);
        } else if depth == 0
            && matches!(token, Token::Word(word) if keywords.contains(&word.as_str()))
            && tokens.get(at + 1) == Some(&Token::Word(name.to_owned()))
        {
            return Some(at + 2);
        }
    }
    None
}

/// The string members of the union type `name`.
fn union_members(tokens: &[Token], name: &str) -> Result<Vec<String>, String> {
    let missing = || format!("claude-hud's config.ts has no union type named {name}");
    let mut at = declaration(tokens, &["type"], name).ok_or_else(missing)?;
    if !tokens.get(at).is_some_and(|t| t.is('=')) {
        return Err(missing());
    }
    at += 1;
    let mut union = tokens.get(at).is_some_and(|t| t.is('|'));
    if union {
        at += 1;
    }
    let mut members = Vec::new();
    loop {
        // A member ends at the next `|`, at the statement's `;`, or where a statement with no `;` is followed by the next one.
        let end = skip_to(tokens, at, |token| {
            token.is('|')
                || token.is(';')
                || matches!(token, Token::Word(word) if matches!(word.as_str(), "export" | "type" | "interface" | "const" | "function"))
        });
        if let [Token::Text(text)] = &tokens[at..end] {
            members.push(text.clone());
        }
        if !tokens.get(end).is_some_and(|t| t.is('|')) {
            break;
        }
        union = true;
        at = end + 1;
    }
    union.then_some(members).ok_or_else(missing)
}

/// Appends the leaf paths of the object literal whose `{` is at `open`, and answers the index after its `}`.
fn leaf_paths(
    tokens: &[Token],
    open: usize,
    prefix: &str,
    out: &mut Vec<String>,
) -> Result<usize, String> {
    let unreadable =
        || "claude-hud's DEFAULT_CONFIG holds syntax this reader does not know".to_owned();
    let ends = |token: &Token| token.is(',') || token.is('}');
    let mut at = open + 1;
    loop {
        let key = match tokens.get(at) {
            Some(token) if token.is('}') => return Ok(at + 1),
            Some(token) if token.is(',') => {
                at += 1;
                continue;
            }
            // A spread assigns no property of its own.
            Some(token) if token.is('.') => {
                at = skip_to(tokens, at, ends);
                continue;
            }
            Some(Token::Word(key) | Token::Text(key)) => key,
            _ => return Err(unreadable()),
        };
        at += 1;
        match tokens.get(at) {
            Some(token) if token.is(':') => {}
            // A shorthand property assigns no value here.
            Some(token) if ends(token) => continue,
            // A method or an accessor is no property assignment.
            Some(token) if token.is('(') => {
                at = skip_to(tokens, at, ends);
                continue;
            }
            Some(Token::Word(_)) if matches!(key.as_str(), "get" | "set" | "async") => {
                at = skip_to(tokens, at, ends);
                continue;
            }
            _ => return Err(unreadable()),
        }
        at += 1;
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        if tokens.get(at).is_some_and(|t| t.is('{')) {
            let close = skip_to(tokens, at + 1, |t| t.is('}'));
            // Only a value that is the object and nothing more is walked.
            if tokens.get(close + 1).is_some_and(ends) {
                at = leaf_paths(tokens, at, &path, out)?;
                continue;
            }
        }
        out.push(path);
        at = skip_to(tokens, at, ends);
    }
}

/// Reads claude-hud's `src/config.ts` source text into its inventory. Fails loudly when the file no longer has the shapes the reader relies on, so a drifting upstream is noticed rather than silently under-read.
pub fn read_inventory(source: &str) -> Result<Inventory, String> {
    let tokens = tokens(source)?;
    let missing = || "claude-hud's config.ts has no DEFAULT_CONFIG object literal".to_owned();
    let after =
        declaration(&tokens, &["const", "let", "var"], "DEFAULT_CONFIG").ok_or_else(missing)?;
    let equals = skip_to(&tokens, after, |t| t.is('=') || t.is(';'));
    let open = equals + 1;
    if !(tokens.get(equals).is_some_and(|t| t.is('='))
        && tokens.get(open).is_some_and(|t| t.is('{')))
    {
        return Err(missing());
    }
    let mut settings = Vec::new();
    leaf_paths(&tokens, open, "", &mut settings)?;
    Ok(Inventory {
        settings,
        elements: union_members(&tokens, "HudElement")?,
        first_line_segments: union_members(&tokens, "FirstLineSegment")?,
    })
}

/// What the checkout has that the inventory lacks, then what the inventory has that the checkout lacks.
fn differences(name: &str, held: &[&str], read: &[String]) -> Vec<String> {
    let missing = read
        .iter()
        .filter(|item| !held.contains(&item.as_str()))
        .map(|item| format!("{name}: {item} is in claude-hud and not in the inventory"));
    let gone = held
        .iter()
        .filter(|item| !read.iter().any(|read| read == *item))
        .map(|item| format!("{name}: {item} is in the inventory and not in claude-hud"));
    missing.chain(gone).collect()
}

/// Every difference between a checkout's inventory and the one held here.
pub fn problems(read: &Inventory) -> Vec<String> {
    [
        differences("settings", &SETTINGS, &read.settings),
        differences("elements", &ELEMENTS, &read.elements),
        differences(
            "firstLineSegments",
            &FIRST_LINE_SEGMENTS,
            &read.first_line_segments,
        ),
    ]
    .concat()
}

pub fn run(args: &[String]) -> ExitCode {
    let Some(checkout) = args.first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let file = std::path::Path::new(checkout).join("src").join("config.ts");
    let inventory = std::fs::read_to_string(&file)
        .map_err(|error| format!("cannot read {}: {error}", file.display()))
        .and_then(|source| read_inventory(&source));
    let inventory = match inventory {
        Ok(inventory) => inventory,
        Err(fault) => {
            eprintln!("claude-hud-inventory: {fault}");
            return ExitCode::from(1);
        }
    };
    if args.get(1).map(String::as_str) != Some("--check") {
        let shown: Value = json!({"settings": inventory.settings, "elements": inventory.elements, "firstLineSegments": inventory.first_line_segments});
        println!("{}", js::stringify_pretty(&shown));
        return ExitCode::SUCCESS;
    }
    let problems = problems(&inventory);
    if problems.is_empty() {
        println!("the inventory matches the checkout");
        ExitCode::SUCCESS
    } else {
        println!("{}", problems.join("\n"));
        ExitCode::from(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"
// A comment with a brace { and a quote '.
export type HudElement = 'project' | 'context';
export type FirstLineSegment =
  | 'model'
  | 'project'
export function label(value: string): string { return value.replace(/[}'"]/g, `${value + '}'}`); }
export const DEFAULT_CONFIG: HudConfig = {
  language: 'en',
  elementOrder: [...DEFAULT_ELEMENT_ORDER],
  gitStatus: { enabled: true, showDirty: true },
  ...SPREAD,
  display: { showModel: true, mergeGroups: [['context', 'usage']], limit: 10 / 2, fixed: {a: 1} as const, },
};
"#;

    #[test]
    fn leaves_are_dotted_paths_and_the_unions_name_their_strings() {
        let inventory = read_inventory(SOURCE).unwrap();
        assert_eq!(
            inventory.settings,
            [
                "language",
                "elementOrder",
                "gitStatus.enabled",
                "gitStatus.showDirty",
                "display.showModel",
                "display.mergeGroups",
                "display.limit",
                "display.fixed"
            ]
        );
        assert_eq!(inventory.elements, ["project", "context"]);
        assert_eq!(inventory.first_line_segments, ["model", "project"]);
    }

    #[test]
    fn a_missing_config_or_union_fails_loudly() {
        assert!(
            read_inventory("export const x = 1;")
                .unwrap_err()
                .contains("no DEFAULT_CONFIG")
        );
        assert!(
            read_inventory("export const DEFAULT_CONFIG = {};")
                .unwrap_err()
                .contains("no union type named HudElement")
        );
        assert!(
            read_inventory("export const DEFAULT_CONFIG = { a b };")
                .unwrap_err()
                .contains("does not know")
        );
    }

    #[test]
    fn a_setting_gained_or_dropped_upstream_is_named() {
        let held = |values: &[&str]| values.iter().map(|&v| v.to_owned()).collect::<Vec<_>>();
        let mut read = Inventory {
            settings: held(&SETTINGS),
            elements: held(&ELEMENTS),
            first_line_segments: held(&FIRST_LINE_SEGMENTS),
        };
        assert!(problems(&read).is_empty());
        read.settings.remove(0);
        read.elements.push("new".to_owned());
        assert_eq!(
            problems(&read),
            [
                "settings: language is in the inventory and not in claude-hud",
                "elements: new is in claude-hud and not in the inventory"
            ]
        );
    }

    /// While the TypeScript statusline's parity map holds its own copy of the inventory, the two must not drift.
    #[test]
    fn the_held_inventory_is_the_one_the_typescript_parity_map_accounts_for() {
        let typescript = include_str!("../../../../src/statusline/parity/inventory.ts");
        for (name, held) in [
            ("settings", &SETTINGS[..]),
            ("elements", &ELEMENTS[..]),
            ("firstLineSegments", &FIRST_LINE_SEGMENTS[..]),
        ] {
            let list = typescript
                .split(&format!("  {name}: ["))
                .nth(1)
                .and_then(|rest| rest.split("\n  ],").next())
                .unwrap();
            let listed: Vec<&str> = list.split('"').skip(1).step_by(2).collect();
            assert_eq!(listed, held, "{name}");
        }
    }
}
