//! Reading a Conventional Commit message the way `conventional-commits-parser` reads it with the `conventionalcommits` preset. commitlint checks a message with one major version of that parser and semantic-release decides a release with an older one, which disagree about footers, notes and references; the [`Dialect`] says which is meant. The `commit-msg` hook and `release` share the rest.

/// The words that close an issue when they stand before a reference.
const REFERENCE_ACTIONS: [&str; 9] = [
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

/// The keywords that start a note about a breaking change.
pub const BREAKING_KEYWORDS: [&str; 2] = ["BREAKING CHANGE", "BREAKING-CHANGE"];

/// The line git writes above the part of a message it discards.
const SCISSOR: &str = "------------------------ >8 ------------------------";

/// Whose reading of a message is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// commitlint, on parser 7: the footer starts at a git trailer.
    Lint,
    /// semantic-release, on parser 6: the footer starts at a line naming an issue, a breaking note needs no colon, an issue number followed by `.` is none, and a `-name-` line takes everything after it out of the message.
    Release,
}

/// An issue a message names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    /// The closing word before the reference, as written.
    pub action: Option<String>,
    pub owner: Option<String>,
    pub repository: Option<String>,
    pub issue: String,
    /// The text the reference was matched in, which tells two references apart.
    raw: String,
}

/// A note of the footer, such as a breaking change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub title: String,
    pub text: String,
}

/// What a revert commit says it reverts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revert {
    pub header: String,
    pub hash: String,
}

/// The parts of a message.
#[derive(Debug, Clone, Default)]
pub struct Message {
    pub header: Option<String>,
    pub kind: Option<String>,
    pub scope: Option<String>,
    pub subject: Option<String>,
    pub body: Option<String>,
    pub footer: Option<String>,
    pub notes: Vec<Note>,
    pub references: Vec<Reference>,
    pub revert: Option<Revert>,
}

/// The message without the newlines around it.
fn trim_newlines(text: &str) -> &str {
    text.trim_matches(['\r', '\n'])
}

/// Splits on `\n` or `\r\n`, keeping a trailing empty line, as `split(/\r?\n/)` does.
pub fn split_lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

fn append(target: &mut Option<String>, line: &str) {
    match target {
        Some(text) if !text.is_empty() => {
            text.push('\n');
            text.push_str(line);
        }
        _ => *target = Some(line.to_owned()),
    }
}

fn is_word(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

/// `type(scope)!: subject`, the `!` required when `breaking` is set. The scope runs to the last `)` that the rest of the pattern can follow.
fn header_parts(header: &str, breaking: bool) -> Option<(&str, &str, &str)> {
    let kind_end = header
        .find(|character| !is_word(character))
        .unwrap_or(header.len());
    let (kind, rest) = header.split_at(kind_end);
    let after = |text: &'_ str| -> Option<usize> {
        if text.starts_with("!: ") {
            Some(3)
        } else if !breaking && text.starts_with(": ") {
            Some(2)
        } else {
            None
        }
    };
    if let Some(scoped) = rest.strip_prefix('(') {
        return scoped.rmatch_indices(')').find_map(|(index, _)| {
            let tail = &scoped[index + 1..];
            after(tail).map(|skip| (kind, &scoped[..index], &tail[skip..]))
        });
    }
    after(rest).map(|skip| (kind, "", &rest[skip..]))
}

/// The text of a breaking or other footer note. commitlint reads `BREAKING CHANGE: text`, optionally after `* `; semantic-release allows any leading white space, `*` and `|`, and white space in place of the colon.
fn note_start(line: &str, dialect: Dialect) -> Option<Note> {
    let separator = |c: char| c == ':' || c.is_whitespace();
    let line = match dialect {
        Dialect::Release => {
            line.trim_start_matches(|c: char| c.is_whitespace() || c == '*' || c == '|')
        }
        Dialect::Lint => match line.strip_prefix('*') {
            Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
            _ => line,
        },
    };
    BREAKING_KEYWORDS.iter().find_map(|keyword| {
        let title = line.get(..keyword.len())?;
        if !title.eq_ignore_ascii_case(keyword) {
            return None;
        }
        let rest = &line[keyword.len()..];
        let text = match dialect {
            Dialect::Lint => rest.strip_prefix(':')?.trim_start(),
            Dialect::Release => rest
                .starts_with(separator)
                .then(|| rest.trim_start_matches(separator))?,
        };
        Some(Note {
            title: title.to_owned(),
            text: text.to_owned(),
        })
    })
}

/// Whether a line is a git trailer: `Token: value` or `Token #value`.
fn is_footer_token(line: &str) -> bool {
    let token_end = if line
        .get(..BREAKING_KEYWORDS[0].len())
        .is_some_and(|start| start.eq_ignore_ascii_case(BREAKING_KEYWORDS[0]))
    {
        BREAKING_KEYWORDS[0].len()
    } else {
        line.find(|character| !(is_word(character) || character == '-'))
            .unwrap_or(line.len())
    };
    if token_end == 0 {
        return false;
    }
    let rest = &line[token_end..];
    if let Some(value) = rest.strip_prefix(':') {
        let mut characters = value.chars();
        return characters.next().is_some_and(char::is_whitespace) && characters.next().is_some();
    }
    let trimmed = rest.trim_start();
    trimmed.len() < rest.len()
        && trimmed
            .strip_prefix('#')
            .is_some_and(|tail| !tail.is_empty())
}

/// Whether the text holds a web address, in which `#` marks a fragment and not an issue.
fn has_url(text: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        text.match_indices(scheme).any(|(index, _)| {
            !text[..index].chars().next_back().is_some_and(is_word)
                && text[index + scheme.len()..]
                    .chars()
                    .next()
                    .is_some_and(|next| {
                        next.is_ascii_alphanumeric() || "-@:%_+.~#?&/=".contains(next)
                    })
        })
    })
}

/// The next `repository#issue` of `sentence` at or after `from`, and where it ends.
fn next_reference(
    sentence: &str,
    from: usize,
    action: Option<&str>,
    dialect: Dialect,
) -> Option<(Reference, usize)> {
    let in_repository =
        |character: char| is_word(character) || matches!(character, '-' | '.' | '/');
    let in_issue = |character: char| is_word(character) || character == '-';
    sentence[from..].match_indices('#').find_map(|(offset, _)| {
        let hash = from + offset;
        let tail = &sentence[hash + 1..];
        let length = tail
            .find(|character| !in_issue(character))
            .unwrap_or(tail.len());
        let ends_well = tail[length..].chars().next().is_none_or(|next| {
            next.is_whitespace()
                || ",;)]".contains(next)
                || (next == '.' && dialect == Dialect::Lint)
        });
        if length == 0 || !ends_well {
            return None;
        }
        let start = sentence[from..hash]
            .char_indices()
            .rev()
            .take_while(|(_, character)| in_repository(*character))
            .last()
            .map_or(hash, |(index, _)| from + index);
        let path = &sentence[start..hash];
        let (owner, repository) = match path.split_once('/') {
            Some((owner, repository)) => (Some(owner), Some(repository)),
            None => (None, Some(path)),
        };
        let kept = |part: Option<&str>| part.filter(|part| !part.is_empty()).map(str::to_owned);
        let end = hash + 1 + length;
        let reference = Reference {
            action: action.map(str::to_owned),
            owner: kept(owner),
            repository: kept(repository),
            issue: tail[..length].to_owned(),
            raw: sentence[from..end].to_owned(),
        };
        Some((reference, end))
    })
}

/// The first closing word at or after `from`, as its start and length. The longest spelling is not preferred: the words are tried in order, as the alternation tries them, and each must be followed by white space to match.
fn next_action(line: &str, from: usize) -> Option<(usize, usize)> {
    line[from..].char_indices().find_map(|(offset, _)| {
        let start = from + offset;
        REFERENCE_ACTIONS.iter().find_map(|word| {
            let found = line.get(start..start + word.len())?;
            (found.eq_ignore_ascii_case(word)
                && line[start + word.len()..].starts_with(char::is_whitespace))
            .then_some((start, word.len()))
        })
    })
}

/// Where a sentence that starts at `from` ends: at the next closing word, or at the end of the line.
fn sentence_end(line: &str, from: usize) -> usize {
    line[from..]
        .char_indices()
        .map(|(offset, _)| from + offset)
        .find(|&index| {
            REFERENCE_ACTIONS.iter().any(|word| {
                line.get(index..index + word.len())
                    .is_some_and(|found| found.eq_ignore_ascii_case(word))
            })
        })
        .unwrap_or(line.len())
}

/// The issues a line names, each with the closing word it follows.
fn references(line: &str, dialect: Dialect) -> Vec<Reference> {
    let mut sentences = Vec::new();
    let mut from = 0;
    while let Some((start, length)) = next_action(line, from) {
        let after = &line[start + length..];
        let begin = start + length + (after.len() - after.trim_start().len());
        let end = sentence_end(line, begin);
        sentences.push((Some(&line[start..start + length]), &line[begin..end]));
        from = end;
    }
    if sentences.is_empty() {
        sentences.push((None, line));
    }
    let mut found = Vec::new();
    for (action, sentence) in sentences {
        if has_url(sentence) {
            continue;
        }
        let mut position = 0;
        while let Some((reference, end)) = next_reference(sentence, position, action, dialect) {
            found.push(reference);
            position = end;
        }
    }
    found
}

/// What the message says it reverts: `Revert "header" This reverts commit <hash>.`
fn revert(input: &str) -> Option<Revert> {
    let rest = ["revert:", "revert"].iter().find_map(|word| {
        let start = input.get(..word.len())?;
        start
            .eq_ignore_ascii_case(word)
            .then(|| &input[word.len()..])
    })?;
    let mut characters = rest.chars();
    if !characters.next()?.is_whitespace() {
        return None;
    }
    let rest = characters.as_str();
    let rest = rest.strip_prefix('"').unwrap_or(rest);
    let lower = rest.to_ascii_lowercase();
    const MARK: &str = "this reverts commit ";
    lower.match_indices(MARK).find_map(|(index, _)| {
        let hash_start = index + MARK.len();
        let tail = &rest[hash_start..];
        let length = tail
            .find(|character| !is_word(character))
            .unwrap_or(tail.len());
        if !tail[length..].starts_with('.') {
            return None;
        }
        let header = rest[..index].trim_end();
        let header = header.strip_suffix('"').unwrap_or(header);
        (!header.is_empty()).then(|| Revert {
            header: header.to_owned(),
            hash: tail[..length].to_owned(),
        })
    })
}

/// Whether the line is a `-name-` marker, which semantic-release's parser files the rest of the message under.
fn takes_the_rest(line: &str, dialect: Dialect) -> bool {
    dialect == Dialect::Release && line.len() > 2 && line.starts_with('-') && line.ends_with('-')
}

/// Parses `input`. `comment` is git's comment character, given for a message file that still holds git's comments and scissors line.
pub fn parse(input: &str, comment: Option<&str>, dialect: Dialect) -> Message {
    let mut lines = split_lines(trim_newlines(input));
    if let Some(comment) = comment {
        let scissor = format!("{comment} {SCISSOR}");
        if let Some(index) = lines.iter().position(|line| *line == scissor) {
            lines.truncate(index);
        }
        lines.retain(|line| !line.starts_with(comment));
    }
    lines.retain(|line| !line.trim_start().starts_with("gpg:"));

    let mut message = Message::default();
    let mut index = 0;
    if let Some(header) = lines.first().copied() {
        index = 1;
        if !header.is_empty() {
            message.header = Some(header.to_owned());
            if let Some((kind, scope, subject)) =
                header_parts(header, true).or_else(|| header_parts(header, false))
            {
                let kept = |part: &str| (!part.is_empty()).then(|| part.to_owned());
                message.kind = kept(kind);
                message.scope = kept(scope);
                message.subject = kept(subject);
            }
            message.references = references(header, dialect);
        }
    }

    let mut in_body = true;
    while index < lines.len() {
        if takes_the_rest(lines[index], dialect) {
            break;
        }
        if let Some(note) = note_start(lines[index], dialect) {
            in_body = false;
            append(&mut message.footer, lines[index]);
            index += 1;
            let mut notes = vec![note];
            while index < lines.len() && !takes_the_rest(lines[index], dialect) {
                if let Some(next) = note_start(lines[index], dialect) {
                    append(&mut message.footer, lines[index]);
                    index += 1;
                    notes.push(next);
                    continue;
                }
                let found = references(lines[index], dialect);
                // What ends the note, and whether that line is still part of its text.
                let (ends, joins) = match dialect {
                    Dialect::Lint => {
                        let token = is_footer_token(lines[index]);
                        (token, !token)
                    }
                    Dialect::Release => (!found.is_empty(), found.is_empty()),
                };
                message.references.extend(found);
                if joins && let Some(note) = notes.last_mut() {
                    note.text = format!("{}\n{}", note.text, lines[index]);
                }
                append(&mut message.footer, lines[index]);
                index += 1;
                if ends {
                    break;
                }
            }
            message.notes.extend(notes);
        }
        if index >= lines.len() || takes_the_rest(lines[index], dialect) {
            break;
        }
        let line = lines[index];
        let found = references(line, dialect);
        in_body = in_body
            && match dialect {
                Dialect::Lint => !is_footer_token(line),
                Dialect::Release => found.is_empty(),
            };
        message.references.extend(found);
        if in_body {
            append(&mut message.body, line);
        } else {
            append(&mut message.footer, line);
        }
        index += 1;
    }

    if message.notes.is_empty()
        && let Some(header) = &message.header
        && let Some((_, _, subject)) = header_parts(header, true)
    {
        message.notes.push(Note {
            title: BREAKING_KEYWORDS[0].to_owned(),
            text: subject.to_owned(),
        });
    }
    message.revert = revert(input);
    for part in [&mut message.body, &mut message.footer] {
        *part = part
            .take()
            .map(|text| trim_newlines(&text).to_owned())
            .filter(|text| !text.is_empty());
    }
    for note in &mut message.notes {
        note.text = trim_newlines(&note.text).to_owned();
    }
    let mut seen = std::collections::BTreeSet::new();
    message.references.retain(|reference| {
        seen.insert(
            format!(
                "{} {}",
                reference.action.as_deref().unwrap_or("null"),
                reference.raw
            )
            .to_lowercase(),
        )
    });
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_splits_into_type_scope_and_subject() {
        let message = parse("fix(cli): answer as before", None, Dialect::Lint);
        assert_eq!(message.kind.as_deref(), Some("fix"));
        assert_eq!(message.scope.as_deref(), Some("cli"));
        assert_eq!(message.subject.as_deref(), Some("answer as before"));
        assert!(message.notes.is_empty());
    }

    #[test]
    fn a_bang_is_a_breaking_note_of_the_subject() {
        let message = parse("feat!: drop the old name", None, Dialect::Lint);
        assert_eq!(message.kind.as_deref(), Some("feat"));
        assert_eq!(message.notes.len(), 1);
        assert_eq!(message.notes[0].text, "drop the old name");
    }

    #[test]
    fn a_header_without_a_colon_has_no_parts() {
        let message = parse("update things", None, Dialect::Lint);
        assert_eq!(message.kind, None);
        assert_eq!(message.subject, None);
    }

    #[test]
    fn body_and_footer_split_at_the_first_trailer_and_comments_are_left_out() {
        let message = parse(
            "fix: a\n\nbody line\n# a comment\n\nBREAKING CHANGE: gone\nstill the note\nRefs: #4\n",
            Some("#"),
            Dialect::Lint,
        );
        assert_eq!(message.body.as_deref(), Some("body line"));
        assert_eq!(
            message.footer.as_deref(),
            Some("BREAKING CHANGE: gone\nstill the note\nRefs: #4")
        );
        assert_eq!(message.notes[0].text, "gone\nstill the note");
    }

    #[test]
    fn references_carry_their_closing_word_and_repository() {
        let found = references("closes #1, fixes owner/repo#2 see (#3)", Dialect::Lint);
        let described: Vec<(Option<&str>, Option<&str>, &str)> = found
            .iter()
            .map(|reference| {
                (
                    reference.action.as_deref(),
                    reference.repository.as_deref(),
                    reference.issue.as_str(),
                )
            })
            .collect();
        assert_eq!(
            described,
            [
                (Some("closes"), None, "1"),
                (Some("fixes"), Some("repo"), "2"),
                (Some("fixes"), None, "3"),
            ]
        );
    }

    #[test]
    fn a_web_address_holds_no_reference() {
        assert!(references("see https://example.com/page#12", Dialect::Lint).is_empty());
    }

    #[test]
    fn a_revert_names_what_it_reverts() {
        let message = parse(
            "Revert \"feat: x\"\n\nThis reverts commit 0123abc.\n",
            None,
            Dialect::Lint,
        );
        assert_eq!(
            message.revert,
            Some(Revert {
                header: "feat: x".to_owned(),
                hash: "0123abc".to_owned()
            })
        );
    }

    #[test]
    fn the_two_readings_differ_where_their_parsers_do() {
        let message = "fix: a\n\nTracked in #5.\nRefs #6\n\nBREAKING CHANGE gone\nsee: that\n";
        let release = parse(message, None, Dialect::Release);
        let issues = |message: &Message| {
            message
                .references
                .iter()
                .map(|reference| reference.issue.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(issues(&release), ["6"]);
        assert_eq!(release.notes[0].text, "gone\nsee: that");
        let lint = parse(message, None, Dialect::Lint);
        assert_eq!(issues(&lint), ["5", "6"]);
        assert!(lint.notes.is_empty());
    }

    #[test]
    fn a_dashed_marker_takes_the_rest_from_a_release_only() {
        let message = "build: bump\n\n---\nupdated:\n\nBREAKING CHANGE: x\n";
        assert!(parse(message, None, Dialect::Release).notes.is_empty());
        assert_eq!(parse(message, None, Dialect::Lint).notes.len(), 1);
    }
}
