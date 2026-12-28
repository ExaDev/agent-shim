//! The release notes: what `@semantic-release/release-notes-generator` writes with the `conventionalcommits` preset and the sections of `release.config.ts`.

use std::cmp::Ordering;
use std::fmt::Write as _;

use super::Commit;

/// Each type the notes show and its section, in the order the sections appear.
const SECTIONS: [(&str, &str); 10] = [
    ("feat", "Features"),
    ("fix", "Bug Fixes"),
    ("perf", "Performance Improvements"),
    ("revert", "Reverts"),
    ("refactor", "Code Refactoring"),
    ("docs", "Documentation"),
    ("build", "Build System"),
    ("ci", "Continuous Integration"),
    ("test", "Tests"),
    ("style", "Styles"),
];

/// The punctuation and symbols of ASCII in the order the root collation gives them, before the digits and letters.
const PUNCTUATION: &str = "\t\n\u{b}\u{c}\r _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// Where a character sorts by its base: punctuation, then digits, then letters in either case.
fn weight(character: char) -> u32 {
    if let Some(index) = PUNCTUATION.find(character) {
        u32::try_from(index).unwrap_or(u32::MAX)
    } else if character.is_ascii_digit() {
        100 + u32::from(character)
    } else if character.is_alphabetic() {
        200 + u32::from(character.to_ascii_lowercase())
    } else {
        90
    }
}

/// `localeCompare` over the texts commit subjects hold: by base characters first, then lower case before upper.
fn collate(left: &str, right: &str) -> Ordering {
    left.chars()
        .map(weight)
        .cmp(right.chars().map(weight))
        .then_with(|| {
            left.chars()
                .map(char::is_uppercase)
                .cmp(right.chars().map(char::is_uppercase))
        })
}

/// The length of the Markdown link `[text](url)` or `[text][ref]` that starts `text`, which holds no reference to link again.
fn link_length(text: &str) -> Option<usize> {
    let mut depth = 0;
    let mut close = None;
    for (index, character) in text.char_indices() {
        match character {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(index);
                    break;
                }
            }
            _ => {}
        }
        if depth > 2 {
            return None;
        }
    }
    let close = close?;
    let after = &text[close + 1..];
    if let Some(label) = after.strip_prefix('[') {
        return label.find(']').map(|end| close + end + 3);
    }
    let target = after.strip_prefix('(')?;
    let mut depth = 0;
    for (index, character) in target.char_indices() {
        match character {
            '(' => depth += 1,
            ')' if depth == 0 => return Some(close + index + 3),
            ')' => depth -= 1,
            '\n' => return None,
            _ => {}
        }
    }
    None
}

/// The length of the code span or fenced block that starts `text`.
fn code_length(text: &str, at_line_start: bool) -> Option<usize> {
    let indent = text.len() - text.trim_start_matches([' ', '\t']).len();
    let body = &text[indent..];
    let mark = body.chars().next()?;
    let run = body.len() - body.trim_start_matches(mark).len();
    if at_line_start && run >= 3 && matches!(mark, '`' | '~') {
        let fence = &body[..run];
        let mut lines = text[indent + run..].split_inclusive('\n');
        let mut end = indent + run + lines.next().map_or(0, str::len);
        for line in lines {
            end += line.len();
            if line.trim() == fence {
                return Some(end);
            }
        }
    }
    if indent == 0 && mark == '`' {
        let fence = &text[..run];
        let line = text[run..].split('\n').next().unwrap_or_default();
        return line.find(fence).map(|end| end + 2 * run);
    }
    None
}

fn url_length(text: &str) -> Option<usize> {
    let scheme = ["https://", "http://"]
        .iter()
        .find(|scheme| text.starts_with(**scheme))?;
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    (end > scheme.len()).then_some(end)
}

/// Links every `#issue` and `@user` of `text` that is not already part of a link, code or address, and records each issue linked in `issues`.
fn linked(text: &str, repository: &str, issues: &mut Vec<String>) -> String {
    let host = repository
        .match_indices('/')
        .nth(2)
        .map_or(repository, |(index, _)| &repository[..index]);
    let lower_or_digit = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let mut result = String::new();
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        let at_line_start = index == 0 || text[..index].ends_with('\n');
        let protected = rest
            .starts_with('[')
            .then(|| link_length(rest))
            .flatten()
            .or_else(|| code_length(rest, at_line_start))
            .or_else(|| url_length(rest));
        if let Some(length) = protected {
            result.push_str(&rest[..length]);
            index += length;
            continue;
        }
        if let Some(tail) = rest.strip_prefix('#') {
            let length = tail.find(|c| !lower_or_digit(c)).unwrap_or(tail.len());
            if length > 0 {
                let found = &rest[..=length];
                let _ = write!(result, "[{found}]({repository}/issues/{})", &tail[..length]);
                issues.push(found.to_owned());
                index += length + 1;
                continue;
            }
        }
        let after_word = text[..index]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if !after_word
            && let Some(tail) = rest.strip_prefix('@')
            && tail.starts_with(lower_or_digit)
        {
            // A name of up to 39 characters, in which single hyphens separate runs.
            let mut length = 1;
            let mut taken = 1;
            let bytes = tail.as_bytes();
            let part =
                |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'/';
            while taken < 39 {
                if bytes.get(length).is_some_and(|&b| part(b)) {
                    length += 1;
                } else if bytes.get(length) == Some(&b'-')
                    && bytes.get(length + 1).is_some_and(|&b| part(b))
                {
                    length += 2;
                } else {
                    break;
                }
                taken += 1;
            }
            let name = &tail[..length];
            if name.contains('/') {
                result.push_str(&rest[..=length]);
            } else {
                let _ = write!(result, "[@{name}]({host}/{name})");
            }
            index += length + 1;
            continue;
        }
        let mut characters = rest.chars();
        if let Some(character) = characters.next() {
            result.push(character);
            index += character.len_utf8();
        }
    }
    result
}

/// One line of a section and what it sorts by.
struct Entry {
    section: String,
    key: String,
    line: String,
}

struct Breaking {
    scope: Option<String>,
    text: String,
}

fn item(text: &str) -> String {
    let lines: Vec<String> = text
        .trim()
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .enumerate()
        .map(|(index, line)| {
            if index > 0 && !line.is_empty() {
                format!("  {line}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    format!("* {}", lines.join("\n"))
}

fn scoped(scope: Option<&str>, text: &str) -> String {
    scope
        .into_iter()
        .map(|scope| format!("**{scope}:**"))
        .chain([text.trim().to_owned()])
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The notes for `commits`, newest first, between the tags `previous` and `tag`.
pub fn render(
    commits: &[Commit],
    repository: &str,
    previous: Option<&str>,
    tag: &str,
    version: &str,
    date: &str,
) -> String {
    let repository = repository.trim_end_matches(".git");
    let mut entries = Vec::new();
    let mut breaking = Vec::new();
    for commit in commits {
        let message = &commit.message;
        let kind = if message.revert.is_some() {
            "revert".to_owned()
        } else {
            message.kind.clone().unwrap_or_default().to_lowercase()
        };
        let section = SECTIONS
            .iter()
            .find(|(name, _)| *name == kind)
            .map(|(_, section)| (*section).to_owned());
        // A breaking change is shown whatever the commit's type.
        if section.is_none() && message.notes.is_empty() {
            continue;
        }
        let scope = message.scope.as_deref().filter(|scope| *scope != "*");
        for note in &message.notes {
            breaking.push(Breaking {
                scope: scope.map(str::to_owned),
                text: linked(&note.text, repository, &mut Vec::new()),
            });
        }
        let mut issues = Vec::new();
        let subject = message
            .subject
            .as_deref()
            .map(|subject| linked(subject, repository, &mut issues));
        let short = &commit.hash[..commit.hash.len().min(7)];
        let mut line = scoped(
            scope,
            subject
                .as_deref()
                .or(message.header.as_deref())
                .unwrap_or_default(),
        );
        let _ = write!(line, " ([{short}]({repository}/commit/{}))", commit.hash);
        for (closing, label) in [(true, ", closes "), (false, ", references ")] {
            let links: Vec<String> = message
                .references
                .iter()
                .filter(|reference| {
                    reference.action.is_some() == closing
                        && !issues.contains(&format!("#{}", reference.issue))
                })
                .map(|reference| {
                    let mut name = String::new();
                    if let Some(owner) = &reference.owner {
                        let _ = write!(name, "{owner}/");
                    }
                    name.push_str(reference.repository.as_deref().unwrap_or_default());
                    let _ = write!(name, "#{}", reference.issue);
                    let base = match &reference.repository {
                        Some(other) => {
                            let host = repository
                                .match_indices('/')
                                .nth(2)
                                .map_or(repository, |(index, _)| &repository[..index]);
                            match &reference.owner {
                                Some(owner) => format!("{host}/{owner}/{other}"),
                                None => format!("{host}/{other}"),
                            }
                        }
                        None => repository.to_owned(),
                    };
                    format!("[{name}]({base}/issues/{})", reference.issue)
                })
                .collect();
            if !links.is_empty() {
                let _ = write!(line, "{label}{}", links.join(" "));
            }
        }
        entries.push(Entry {
            section: section.unwrap_or_else(|| message.kind.clone().unwrap_or_default()),
            key: format!(
                "{}{}",
                scope.unwrap_or_default(),
                subject.unwrap_or_default()
            ),
            line,
        });
    }

    let header = match previous {
        Some(previous) => {
            format!("## [{version}]({repository}/compare/{previous}...{tag}) ({date})")
        }
        None => format!("## {version} ({date})"),
    };
    let mut segments = vec![header];
    if !breaking.is_empty() {
        breaking.sort_by(|left, right| collate(&left.text, &right.text));
        let items: Vec<String> = breaking
            .iter()
            .map(|note| item(&scoped(note.scope.as_deref(), &note.text)))
            .collect();
        segments.push(format!("### ⚠ BREAKING CHANGES\n\n{}", items.join("\n")));
    }
    let rank = |section: &str| SECTIONS.iter().position(|(_, name)| *name == section);
    let mut sections: Vec<String> = Vec::new();
    for entry in &entries {
        if !sections.contains(&entry.section) {
            sections.push(entry.section.clone());
        }
    }
    sections.sort_by_key(|section| rank(section));
    for section in sections {
        let mut lines: Vec<&Entry> = entries
            .iter()
            .filter(|entry| entry.section == section)
            .collect();
        lines.sort_by(|left, right| collate(&left.key, &right.key));
        let items: Vec<String> = lines.iter().map(|entry| item(&entry.line)).collect();
        if section.is_empty() {
            segments.push(items.join("\n"));
        } else {
            segments.push(format!("### {section}\n\n{}", items.join("\n")));
        }
    }
    format!("{}\n", segments.join("\n\n").trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conventional::{self, Dialect};

    const REPOSITORY: &str = "https://github.com/owner/name";

    fn commit(hash: &str, message: &str) -> Commit {
        Commit {
            hash: hash.to_owned(),
            message: conventional::parse(message, None, Dialect::Release),
        }
    }

    #[test]
    fn sections_follow_their_order_and_lines_sort_by_scope_and_subject() {
        let commits = [
            commit("1111111aaaa", "docs: z"),
            commit("2222222aaaa", "fix(b): second"),
            commit("3333333aaaa", "fix(a): first\n\nCloses #4\nRefs: #5"),
            commit("4444444aaaa", "chore: hidden"),
            commit("5555555aaaa", "feat!: gone"),
        ];
        let text = render(
            &commits,
            REPOSITORY,
            Some("v1.0.0"),
            "v2.0.0",
            "2.0.0",
            "2026-01-02",
        );
        let line = |hash: &str| format!("([{hash}]({REPOSITORY}/commit/{hash}aaaa))");
        let expected = format!(
            "## [2.0.0]({REPOSITORY}/compare/v1.0.0...v2.0.0) (2026-01-02)\n\n### ⚠ BREAKING CHANGES\n\n* gone\n\n### Features\n\n* gone {}\n\n### Bug Fixes\n\n* **a:** first {}, closes [#4]({REPOSITORY}/issues/4), references [#5]({REPOSITORY}/issues/5)\n* **b:** second {}\n\n### Documentation\n\n* z {}\n",
            line("5555555"),
            line("3333333"),
            line("2222222"),
            line("1111111"),
        );
        assert_eq!(text, expected);
    }

    #[test]
    fn an_issue_in_a_subject_is_linked_once() {
        let mut issues = Vec::new();
        assert_eq!(
            linked(
                "see #7 and `#8` and @someone, @types/node",
                REPOSITORY,
                &mut issues
            ),
            format!(
                "see [#7]({REPOSITORY}/issues/7) and `#8` and [@someone](https://github.com/someone), @types/node"
            )
        );
        assert_eq!(issues, ["#7"]);
    }

    #[test]
    fn punctuation_sorts_before_digits_and_letters_and_lower_case_before_upper() {
        let mut words = ["b", "A", "a", "1", "-x", "[y"];
        words.sort_by(|left, right| collate(left, right));
        assert_eq!(words, ["-x", "[y", "1", "a", "A", "b"]);
    }
}
