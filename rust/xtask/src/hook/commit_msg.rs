//! The rules `commitlint --edit` applies to a message with `@commitlint/config-conventional`, and the refusal of a `Claude-Session:` line.

use crate::conventional::{self, Dialect, Message, split_lines};

/// The longest header and the longest body or footer line, in UTF-16 code units as commitlint counts.
const LINE_LIMIT: usize = 100;

const TYPES: [&str; 11] = [
    "build", "chore", "ci", "docs", "feat", "fix", "perf", "refactor", "revert", "style", "test",
];

/// What a message breaks.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

fn starts_ignoring_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// Whether the text is a version, as `semver.valid` reads one.
fn is_version(text: &str) -> bool {
    let text = text.strip_prefix('v').unwrap_or(text);
    let (text, build) = text
        .split_once('+')
        .map_or((text, None), |(a, b)| (a, Some(b)));
    let (core, pre) = text
        .split_once('-')
        .map_or((text, None), |(a, b)| (a, Some(b)));
    let dotted = |part: &str| {
        part.split('.').all(|piece| {
            !piece.is_empty()
                && piece
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    };
    let numbers: Vec<&str> = core.split('.').collect();
    numbers.len() == 3
        && numbers.iter().all(|number| {
            !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && (number.len() == 1 || !number.starts_with('0'))
        })
        && pre.is_none_or(dotted)
        && build.is_none_or(dotted)
}

/// A release commit's header: a version, with the `chore:` prefix and the skip marker left out.
fn is_release(message: &str) -> bool {
    let mut line = message.split('\n').next().unwrap_or_default();
    if let Some(rest) = line.strip_prefix("chore") {
        let rest = match rest.strip_prefix('(') {
            Some(scoped) => scoped.split_once(')').map(|(_, after)| after),
            None => Some(rest),
        };
        if let Some(after) = rest.and_then(|rest| rest.strip_prefix(':')) {
            line = after;
        }
    }
    let mut line = line.to_owned();
    for (open, close) in [('[', ']'), ('(', ')')] {
        for marker in [
            "skip ci",
            "skip-ci",
            "ci skip",
            "ci-skip",
            "skip skip",
            "ci ci",
        ] {
            let marker = format!("{open}{marker}{close}");
            if let Some(index) = line.to_ascii_lowercase().find(&marker) {
                line.replace_range(index..index + marker.len(), "");
                break;
            }
        }
    }
    is_version(line.trim())
}

/// The messages commitlint accepts without reading: merges, reverts, fixups and release commits.
fn is_ignored(message: &str) -> bool {
    let merge = split_lines(message).iter().any(|line| {
        line.starts_with("Merge pull request")
            || line.starts_with("Merge tag ")
            || line.starts_with("Merge branch ")
            || line
                .strip_prefix("Merge ")
                .is_some_and(|rest| rest.contains(" into "))
    });
    let started = [
        "Revert ",
        "revert ",
        "Reapply ",
        "reapply ",
        "amend!",
        "fixup!",
        "squash!",
        "Merge remote-tracking branch",
        "Automatic merge",
    ]
    .iter()
    .any(|start| message.starts_with(start));
    let first = message.split('\n').next().unwrap_or_default();
    let merged = first.starts_with("Merged ")
        && (first[7..].contains("in ")
            || first[7..].contains("into ")
            || first.starts_with("Merged PR ") && first.contains(": "));
    let auto = first.starts_with("Auto-merged ") && first.contains(" into ");
    merge || started || merged || auto || is_release(message)
}

/// Whether every line is within the limit or holds a web address, which cannot be wrapped.
fn within_limit(text: &str) -> bool {
    split_lines(text).iter().all(|line| {
        line.encode_utf16().count() <= LINE_LIMIT
            || ["http://", "https://"].iter().any(|scheme| {
                line.match_indices(scheme).any(|(index, _)| {
                    !line[..index]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                        && line[index + scheme.len()..]
                            .chars()
                            .next()
                            .is_some_and(|c| !c.is_whitespace())
                })
            })
    })
}

/// The text without what is quoted in backticks or quotation marks, which may hold names of any case.
fn without_quoted(text: &str) -> String {
    let mut kept = String::new();
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        let after = &rest[character.len_utf8()..];
        if matches!(character, '`' | '"' | '\'')
            && let Some(end) = after.find(character)
            && !after[..end].contains(['\n', '\r'])
        {
            rest = &after[end + 1..];
            continue;
        }
        kept.push(character);
        rest = after;
    }
    kept.trim().to_owned()
}

fn upper_first(text: &str) -> String {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) if first.len_utf16() == 1 => first.to_uppercase().chain(characters).collect(),
        _ => text.to_owned(),
    }
}

/// Whether the character is a titlecase letter, such as the digraph `ǅ`.
fn is_titlecase(character: char) -> bool {
    matches!(
        character,
        '\u{1c5}' | '\u{1c8}' | '\u{1cb}' | '\u{1f2}' | '\u{1f88}'..='\u{1f8f}' | '\u{1f98}'..='\u{1f9f}'
            | '\u{1fa8}'..='\u{1faf}' | '\u{1fbc}' | '\u{1fcc}' | '\u{1ffc}'
    )
}

/// The words of `es-toolkit`'s `words`: capitalised words, numbers, runs of capitals, pictographs and other letters. Titlecase letters and letter numbers are in none of them.
fn words(text: &str) -> Vec<String> {
    let characters: Vec<char> = text.chars().collect();
    let upper = |index: usize| characters.get(index).is_some_and(|c| c.is_uppercase());
    let lower = |index: usize| characters.get(index).is_some_and(|c| c.is_lowercase());
    let run = |mut index: usize, test: &dyn Fn(usize) -> bool| {
        while test(index) {
            index += 1;
        }
        index
    };
    let pictograph = |character: char| {
        let code = u32::from(character);
        agent_shim_core::unicode_tables::EXTENDED_PICTOGRAPHIC
            .iter()
            .any(|&(low, high)| (low..=high).contains(&code))
    };
    let mut found = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        let after_capital = index + usize::from(upper(index));
        let end = if lower(after_capital) {
            run(after_capital, &lower)
        } else if characters[index].is_ascii_digit() {
            run(index, &|i| {
                characters.get(i).is_some_and(char::is_ascii_digit)
            })
        } else if upper(index) {
            let end = run(index, &upper);
            if lower(end) { end - 1 } else { end }
        } else if pictograph(characters[index]) {
            index + 1
        } else {
            run(index, &|i| {
                characters
                    .get(i)
                    .is_some_and(|&c| c.is_alphabetic() && !c.is_numeric() && !is_titlecase(c))
            })
        };
        if end > index {
            found.push(characters[index..end].iter().collect());
            index = end;
        } else {
            index += 1;
        }
    }
    found
}

/// Letters whose marks `deburr` removes, and the apostrophes the case functions drop: a text holding one never equals its recased form.
fn loses_characters(text: &str) -> bool {
    text.chars().any(|character| {
        matches!(character, '\'' | '\u{2019}' | '\u{300}'..='\u{36f}')
            || matches!(character, '\u{c0}'..='\u{17f}')
                && !matches!(character, '\u{d7}' | '\u{f7}')
    })
}

fn capitalised(word: &str) -> String {
    upper_first(&word.to_lowercase())
}

#[derive(Debug, Clone, Copy)]
enum Case {
    Sentence,
    Start,
    Pascal,
    Upper,
    Lower,
}

impl Case {
    fn apply(self, text: &str) -> Option<String> {
        Some(match self {
            Self::Sentence => upper_first(text),
            Self::Upper => text.to_uppercase(),
            Self::Lower => text.to_lowercase(),
            Self::Start | Self::Pascal if loses_characters(text) => return None,
            Self::Start => words(text.trim())
                .iter()
                .map(|word| {
                    if *word == word.to_uppercase() {
                        word.clone()
                    } else {
                        capitalised(word)
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
            Self::Pascal => {
                let words = words(text);
                let joined: String = words
                    .iter()
                    .enumerate()
                    .map(|(index, word)| {
                        if index == 0 {
                            word.to_lowercase()
                        } else {
                            capitalised(word)
                        }
                    })
                    .collect();
                upper_first(&joined)
            }
        })
    }

    /// Whether the text, without its quoted parts, is already written in this case. Nothing left, or a leading digit, is in every case.
    fn holds(self, text: &str) -> bool {
        let input = without_quoted(text);
        match self.apply(&input) {
            Some(changed) => {
                changed.is_empty()
                    || changed.starts_with(|c: char| c.is_ascii_digit())
                    || changed == input
            }
            None => false,
        }
    }
}

fn rules(raw: &str, parsed: &Message) -> Report {
    let mut report = Report::default();
    let raw_lines = split_lines(raw);
    let header = parsed.header.as_deref().unwrap_or_default();
    if parsed.body.is_some() && raw_lines.get(1) != Some(&"") {
        report
            .warnings
            .push("body must have leading blank line [body-leading-blank]".to_owned());
    }
    if let Some(footer) = &parsed.footer {
        let first = split_lines(footer)[0];
        let before = match raw_lines.iter().position(|line| *line == first) {
            Some(0) => raw_lines.last(),
            Some(index) => raw_lines.get(index - 1),
            None => raw_lines.get(raw_lines.len().saturating_sub(2)),
        };
        if before != Some(&"") {
            report
                .warnings
                .push("footer must have leading blank line [footer-leading-blank]".to_owned());
        }
    }
    let mut refuse = |broken: bool, rule: &str, message: &str| {
        if broken {
            report.errors.push(format!("{message} [{rule}]"));
        }
    };
    for (part, name) in [(&parsed.body, "body"), (&parsed.footer, "footer")] {
        refuse(
            part.as_deref().is_some_and(|text| !within_limit(text)),
            &format!("{name}-max-line-length"),
            &format!("{name}'s lines must not be longer than {LINE_LIMIT} characters"),
        );
    }
    let length = header.encode_utf16().count();
    refuse(
        length > LINE_LIMIT,
        "header-max-length",
        &format!(
            "header must not be longer than {LINE_LIMIT} characters, current length is {length}"
        ),
    );
    refuse(
        header != header.trim(),
        "header-trim",
        "header must not start or end with whitespace",
    );
    if let Some(subject) = &parsed.subject
        && subject
            .chars()
            .next()
            .is_some_and(|c| c.is_lowercase() || c.is_uppercase() || is_titlecase(c))
    {
        let named = [
            (Case::Sentence, "sentence-case"),
            (Case::Start, "start-case"),
            (Case::Pascal, "pascal-case"),
            (Case::Upper, "upper-case"),
        ];
        let matched: Vec<&str> = named
            .iter()
            .filter(|(case, _)| case.holds(subject))
            .map(|(_, name)| *name)
            .collect();
        refuse(
            !matched.is_empty(),
            "subject-case",
            &format!("subject must not be {}", matched.join(", ")),
        );
    }
    refuse(
        parsed.subject.is_none(),
        "subject-empty",
        "subject may not be empty",
    );
    let colon_last = header
        .find(':')
        .is_some_and(|index| index > 0 && index + 1 == header.len());
    refuse(
        !colon_last && header.ends_with('.') && !header.ends_with("..."),
        "subject-full-stop",
        "subject may not end with full stop",
    );
    match &parsed.kind {
        Some(kind) => {
            refuse(
                !Case::Lower.holds(kind),
                "type-case",
                "type must be lower-case",
            );
            refuse(
                !TYPES.contains(&kind.as_str()),
                "type-enum",
                &format!("type must be one of [{}]", TYPES.join(", ")),
            );
        }
        None => refuse(true, "type-empty", "type may not be empty"),
    }
    report
}

/// What is wrong with the message file git prepared, read with `comment` as git's comment character.
pub fn check(file: &str, comment: &str) -> Report {
    if split_lines(file)
        .iter()
        .any(|line| starts_ignoring_case(line, "Claude-Session:"))
    {
        return Report {
            errors: vec!["'Claude-Session:' lines are not allowed in commit messages.".to_owned()],
            warnings: Vec::new(),
        };
    }
    // commitlint reads the file and adds a newline.
    let message = format!("{file}\n");
    if is_ignored(message.trim_end()) {
        return Report::default();
    }
    // git itself aborts an empty message, so commitlint leaves it alone.
    if message.trim().is_empty() {
        return Report::default();
    }
    let parsed = conventional::parse(&message, Some(comment), Dialect::Lint);
    if parsed.header.is_none() && parsed.body.is_none() && parsed.footer.is_none() {
        return Report::default();
    }
    rules(&message, &parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules_broken(message: &str) -> Vec<String> {
        check(message, "#")
            .errors
            .iter()
            .filter_map(|error| {
                error
                    .rsplit_once('[')
                    .map(|(_, rule)| rule.trim_end_matches(']').to_owned())
            })
            .collect()
    }

    #[test]
    fn a_conventional_message_passes() {
        for message in [
            "fix(cli): answer as the TypeScript does\n",
            "feat!: drop it\n\nBREAKING CHANGE: gone\n",
            "refactor: `Eslint` configuration\n",
            "chore(release): 1.2.3 [skip ci]\n\nnotes\n",
            "Merge branch 'main' into topic\n",
            "fixup! whatever\n",
            "Revert \"feat: x\"\n",
            "v1.2.3\n",
        ] {
            assert_eq!(check(message, "#"), Report::default(), "{message}");
        }
    }

    #[test]
    fn each_rule_refuses_what_it_names() {
        let long = "x".repeat(101);
        for (message, rules) in [
            (
                "update things\n".to_owned(),
                vec!["subject-empty", "type-empty"],
            ),
            ("wip: x\n".to_owned(), vec!["type-enum"]),
            ("Fix: x\n".to_owned(), vec!["type-case", "type-enum"]),
            ("fix: Add a thing\n".to_owned(), vec!["subject-case"]),
            ("fix: Add A Thing\n".to_owned(), vec!["subject-case"]),
            ("fix: AddThing\n".to_owned(), vec!["subject-case"]),
            ("fix: ADD\n".to_owned(), vec!["subject-case"]),
            ("fix: \u{1c5}\n".to_owned(), vec!["subject-case"]),
            ("fix: a thing.\n".to_owned(), vec!["subject-full-stop"]),
            (format!("fix: {long}\n"), vec!["header-max-length"]),
            (format!("fix: a\n\n{long}\n"), vec!["body-max-line-length"]),
            (
                format!("fix: a\n\nRefs: {long}\n"),
                vec!["footer-max-line-length"],
            ),
        ] {
            assert_eq!(rules_broken(&message), rules, "{message}");
        }
    }

    #[test]
    fn a_long_line_with_a_web_address_passes() {
        let message = format!("fix: a\n\nsee https://example.com/{}\n", "x".repeat(120));
        assert!(rules_broken(&message).is_empty());
    }

    #[test]
    fn a_session_trailer_is_refused_in_any_case() {
        let report = check("fix: a\n\nclaude-session: x\n", "#");
        assert!(report.errors[0].contains("Claude-Session"));
    }

    #[test]
    fn a_body_without_a_blank_line_is_only_a_warning() {
        let report = check("fix: a\nbody\n", "#");
        assert!(report.errors.is_empty());
        assert_eq!(report.warnings.len(), 1);
    }

    #[test]
    fn an_empty_message_is_left_to_git() {
        assert_eq!(check("\n", "#"), Report::default());
    }
}
