//! The git clean filter: redacts known secret shapes from what enters the object store, leaving the working file alone. It is a line-for-line port of the pattern pass of the Python filter the repository's `filter=secrets` attribute names; the workspace's dependency allowlist has no regular expression crate with captures, so each pattern is written out as parts.

use std::io::{self, BufRead, Write};

/// A character class.
type Class = fn(char) -> bool;

/// One piece of a pattern.
enum Part {
    /// Exactly this text.
    Text(&'static str),
    /// One character of the class.
    One(Class),
    /// At least, and at most, this many characters of the class, as many as the rest of the pattern allows.
    Run(Class, usize, usize),
    /// The first of these that lets the rest of the pattern match.
    Either(&'static [&'static [Part]]),
    /// Remembers the position, for the replacement to copy from.
    Mark(usize),
    /// Between a word character and anything else.
    Boundary,
    /// Not after a character of the class.
    NotAfter(Class),
    /// Not before any of these.
    NotBefore(&'static [&'static str]),
}

/// One piece of a replacement.
enum Out {
    Text(&'static str),
    /// The text between the marks `2n` and `2n + 1`.
    Group(usize),
}

struct Pattern {
    parts: &'static [Part],
    replacement: &'static [Out],
}

const MARKS: usize = 4;
type Marks = [usize; MARKS];

/// The parts still to match after the ones in hand.
struct Rest<'a> {
    parts: &'a [Part],
    next: Option<&'a Rest<'a>>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

fn at_boundary(text: &[char], position: usize) -> bool {
    let before = position > 0 && is_word(text[position - 1]);
    let after = text.get(position).is_some_and(|&c| is_word(c));
    before != after
}

fn starts(text: &[char], position: usize, literal: &str) -> Option<usize> {
    let mut end = position;
    for expected in literal.chars() {
        if text.get(end) != Some(&expected) {
            return None;
        }
        end += 1;
    }
    Some(end)
}

/// Where a match of `parts` then `next` starting at `position` ends.
fn matches(
    text: &[char],
    position: usize,
    parts: &[Part],
    next: Option<&Rest>,
    marks: &mut Marks,
) -> Option<usize> {
    let Some((part, others)) = parts.split_first() else {
        return match next {
            Some(rest) => matches(text, position, rest.parts, rest.next, marks),
            None => Some(position),
        };
    };
    let onwards = |end: usize, marks: &mut Marks| matches(text, end, others, next, marks);
    match *part {
        Part::Text(literal) => starts(text, position, literal).and_then(|end| onwards(end, marks)),
        Part::One(class) => text
            .get(position)
            .filter(|&&c| class(c))
            .and_then(|_| onwards(position + 1, marks)),
        Part::Run(class, least, most) => {
            let available = text[position..]
                .iter()
                .take(most)
                .take_while(|&&c| class(c))
                .count();
            (least..=available)
                .rev()
                .find_map(|length| onwards(position + length, marks))
        }
        Part::Either(choices) => choices.iter().find_map(|choice| {
            let rest = Rest {
                parts: others,
                next,
            };
            matches(text, position, choice, Some(&rest), marks)
        }),
        Part::Mark(index) => {
            marks[index] = position;
            onwards(position, marks)
        }
        Part::Boundary => at_boundary(text, position)
            .then(|| onwards(position, marks))
            .flatten(),
        Part::NotAfter(class) => (position == 0 || !class(text[position - 1]))
            .then(|| onwards(position, marks))
            .flatten(),
        Part::NotBefore(literals) => literals
            .iter()
            .all(|literal| starts(text, position, literal).is_none())
            .then(|| onwards(position, marks))
            .flatten(),
    }
}

/// Every match of the pattern, left to right and not overlapping, replaced.
fn replace(line: Vec<char>, pattern: &Pattern) -> Vec<char> {
    let mut result = Vec::with_capacity(line.len());
    let mut position = 0;
    while position < line.len() {
        let mut marks = [0; MARKS];
        match matches(&line, position, pattern.parts, None, &mut marks) {
            Some(end) if end > position => {
                for piece in pattern.replacement {
                    match *piece {
                        Out::Text(text) => result.extend(text.chars()),
                        Out::Group(group) => {
                            result.extend_from_slice(&line[marks[2 * group]..marks[2 * group + 1]]);
                        }
                    }
                }
                position = end;
            }
            _ => {
                result.push(line[position]);
                position += 1;
            }
        }
    }
    result
}

const ANY: usize = usize::MAX;

fn alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}
fn alnum_underscore(c: char) -> bool {
    alnum(c) || c == '_'
}
fn alnum_underscore_dash(c: char) -> bool {
    alnum(c) || matches!(c, '_' | '-')
}
fn alnum_dash(c: char) -> bool {
    alnum(c) || c == '-'
}
fn ops_body(c: char) -> bool {
    alnum(c) || matches!(c, '_' | '-' | '=')
}
fn upper_digit(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}
fn lower_hex(c: char) -> bool {
    matches!(c, '0'..='9' | 'a'..='f')
}
fn base64(c: char) -> bool {
    alnum(c) || matches!(c, '+' | '/')
}
fn base64_padded(c: char) -> bool {
    base64(c) || c == '='
}
fn equals(c: char) -> bool {
    c == '='
}
fn digit(c: char) -> bool {
    c.is_ascii_digit()
}
fn bearer_body(c: char) -> bool {
    alnum(c) || matches!(c, '_' | '-' | '.')
}
fn host_part(c: char) -> bool {
    c != ':' && !space(c)
}
fn password_part(c: char) -> bool {
    c != '@' && !space(c)
}
fn value_body(c: char) -> bool {
    alnum(c) || matches!(c, '_' | '/' | '.' | '+' | '-')
}
fn quote(c: char) -> bool {
    matches!(c, '\'' | '"')
}
/// What makes a name part of a longer identifier or a property write, and so no environment assignment.
fn name_prefix(c: char) -> bool {
    is_word(c) || matches!(c, '.' | '"' | '\'' | ']')
}
fn gh_kind(c: char) -> bool {
    "porsu".contains(c)
}
fn slack_kind(c: char) -> bool {
    "bpas".contains(c)
}
fn stripe_kind(c: char) -> bool {
    "sr".contains(c)
}
fn digitalocean_kind(c: char) -> bool {
    "prs".contains(c)
}

/// The common shape: a prefix that is kept and a secret that becomes `REDACTED`.
macro_rules! prefixed {
    ([$($prefix:expr),+], $secret:expr) => {
        Pattern {
            parts: &[Part::Mark(0), $($prefix),+, Part::Mark(1), $secret],
            replacement: &[Out::Group(0), Out::Text("REDACTED")],
        }
    };
}

const UUID: [Part; 9] = [
    Part::Run(lower_hex, 8, 8),
    Part::Text("-"),
    Part::Run(lower_hex, 4, 4),
    Part::Text("-"),
    Part::Run(lower_hex, 4, 4),
    Part::Text("-"),
    Part::Run(lower_hex, 4, 4),
    Part::Text("-"),
    Part::Run(lower_hex, 12, 12),
];

const SECRET_NAMES: &[&[Part]] = &[
    &[Part::Text("API_KEY")],
    &[Part::Text("SECRET_KEY")],
    &[Part::Text("PRIVATE_KEY")],
    &[Part::Text("PASSWORD")],
    &[Part::Text("DB_PASSWORD")],
    &[Part::Text("DATABASE_PASSWORD")],
    &[Part::Text("SECRET_KEY_BASE")],
    &[Part::Text("ENCRYPTION_KEY")],
    &[Part::Text("JWT_SECRET")],
    &[Part::Text("ACCESS_TOKEN")],
    &[Part::Text("AUTH_TOKEN")],
    &[Part::Text("AWS_SECRET_ACCESS_KEY")],
    &[Part::Text("ANTHROPIC_API_KEY")],
    &[Part::Text("OPENAI_API_KEY")],
    &[Part::Text("OPENROUTER_API_KEY")],
    &[Part::Text("CLOUDFLARE_API_TOKEN")],
    &[Part::Text("CLOUDFLARE_API_KEY")],
    &[Part::Text("GH_TOKEN")],
    &[Part::Text("GITHUB_TOKEN")],
    &[Part::Text("NPM_TOKEN")],
];

/// Values that stand for a secret in documentation.
const PLACEHOLDERS: &[&str] = &[
    "your",
    "YOUR_",
    "changeme",
    "placeholder",
    "example",
    "xxx",
    "FIXME",
    "<",
];

/// The encoded `BEGIN ... PRIVATE KEY` line of each key type, as a kubeconfig or a Kubernetes Secret holds it.
const ENCODED_KEY_HEADERS: &[&[Part]] = &[
    &[Part::Text("LS0tLS1CRUdJTiBQUklWQVRFIEtFWS0tLS")],
    &[Part::Text("LS0tLS1CRUdJTiBFQyBQUklWQVRFIEtFWS0tLS")],
    &[Part::Text("LS0tLS1CRUdJTiBSU0EgUFJJVkFURSBLRVktLS0t")],
    &[Part::Text("LS0tLS1CRUdJTiBPUEVOU1NIIFBSSVZBVEUgS0VZLS0tL")],
    &[Part::Text(
        "LS0tLS1CRUdJTiBFTkNSWVBURUQgUFJJVkFURSBLRVktLS0t",
    )],
    &[Part::Text("LS0tLS1CRUdJTiBEU0EgUFJJVkFURSBLRVktLS0t")],
];

/// The patterns in the order they are applied: an earlier redaction is what a later pattern reads.
const PATTERNS: &[Pattern] = &[
    prefixed!(
        [Part::Text("gh"), Part::One(gh_kind), Part::Text("_")],
        Part::Run(alnum_underscore, 36, ANY)
    ),
    prefixed!(
        [
            Part::Text("cf"),
            Part::Either(&[&[Part::Text("at")], &[Part::Text("ut")]]),
            Part::Text("_")
        ],
        Part::Run(alnum, 32, ANY)
    ),
    prefixed!(
        [Part::Text("github_pat_")],
        Part::Run(alnum_underscore, 50, ANY)
    ),
    prefixed!([Part::Text("cfk_")], Part::Run(alnum, 32, ANY)),
    prefixed!(
        [Part::Text("pypi-")],
        Part::Run(alnum_underscore_dash, 50, ANY)
    ),
    Pattern {
        parts: &[
            Part::Boundary,
            Part::Mark(0),
            Part::Text("hf_"),
            Part::Mark(1),
            Part::Run(alnum, 30, ANY),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED")],
    },
    Pattern {
        parts: &[
            Part::Boundary,
            Part::Mark(0),
            Part::Text("ops_"),
            Part::Mark(1),
            Part::Text("eyJ"),
            Part::Run(ops_body, 50, ANY),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED")],
    },
    prefixed!(
        [Part::Text("dckr_pat_")],
        Part::Run(alnum_underscore_dash, 20, ANY)
    ),
    Pattern {
        parts: &[
            Part::Boundary,
            Part::Mark(0),
            Part::Text("sbp_"),
            Part::Mark(1),
            Part::Run(lower_hex, 40, 40),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED")],
    },
    prefixed!(
        [Part::Text("glpat-")],
        Part::Run(alnum_underscore_dash, 20, ANY)
    ),
    prefixed!([Part::Text("ctxt_secret_")], Part::Run(alnum, 20, ANY)),
    prefixed!(
        [Part::Text("xox"), Part::One(slack_kind), Part::Text("-")],
        Part::Run(alnum_dash, 10, ANY)
    ),
    Pattern {
        parts: &[
            Part::Mark(0),
            Part::Either(&[
                &[Part::Text("AKIA")],
                &[Part::Text("ABIA")],
                &[Part::Text("ACCA")],
                &[Part::Text("ASIA")],
            ]),
            Part::Mark(1),
            Part::Run(upper_digit, 16, 16),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTEDREDACTED")],
    },
    Pattern {
        parts: &[
            Part::Mark(0),
            Part::Text("\"aws_secret_access_key\""),
            Part::Run(space, 0, ANY),
            Part::Text(":"),
            Part::Run(space, 0, ANY),
            Part::Text("\""),
            Part::Mark(1),
            Part::Run(base64_padded, 40, 40),
            Part::Mark(2),
            Part::Text("\""),
            Part::Mark(3),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED"), Out::Group(1)],
    },
    prefixed!(
        [Part::Text("AIza"), Part::NotBefore(&["REDACTED"])],
        Part::Run(alnum_underscore_dash, 35, ANY)
    ),
    Pattern {
        parts: &[
            Part::Boundary,
            Part::Mark(0),
            Part::Text("1//"),
            Part::Mark(1),
            Part::Run(alnum_underscore_dash, 24, ANY),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED")],
    },
    prefixed!(
        [
            Part::One(stripe_kind),
            Part::Text("k_"),
            Part::Either(&[&[Part::Text("live")], &[Part::Text("test")]]),
            Part::Text("_")
        ],
        Part::Run(alnum, 24, ANY)
    ),
    Pattern {
        parts: &[
            Part::Mark(0),
            Part::Text("SG."),
            Part::Mark(1),
            Part::Run(alnum_underscore_dash, 22, 22),
            Part::Text("."),
            Part::Run(alnum_underscore_dash, 43, 43),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED.REDACTED")],
    },
    prefixed!([Part::Text("lin_api_")], Part::Run(alnum, 24, ANY)),
    prefixed!([Part::Text("npm_")], Part::Run(alnum, 36, ANY)),
    prefixed!(
        [
            Part::Text("do"),
            Part::One(digitalocean_kind),
            Part::Text("o_v1_")
        ],
        Part::Run(alnum, 24, ANY)
    ),
    prefixed!(
        [Part::Text("sk-ant-")],
        Part::Run(alnum_underscore_dash, 8, ANY)
    ),
    prefixed!(
        [Part::Text("sk-proj-")],
        Part::Run(alnum_underscore_dash, 20, ANY)
    ),
    prefixed!([Part::Text("sk-or-v1-")], Part::Run(alnum, 20, ANY)),
    Pattern {
        parts: &[
            Part::Boundary,
            Part::Text("sk-"),
            Part::Run(alnum, 40, ANY),
            Part::Boundary,
        ],
        replacement: &[Out::Text("sk-REDACTED")],
    },
    prefixed!([Part::Text("Bearer ")], Part::Run(bearer_body, 40, ANY)),
    Pattern {
        parts: &[
            Part::Mark(0),
            Part::Text("Bearer "),
            Part::Mark(1),
            Part::Either(&[&UUID]),
        ],
        replacement: &[
            Out::Group(0),
            Out::Text("REDACTED-REDACTED-REDACTED-REDACTED-REDACTED"),
        ],
    },
    Pattern {
        parts: &[
            Part::Mark(0),
            Part::Text("Bearer "),
            Part::Mark(1),
            Part::Text("eyJ"),
            Part::Run(alnum_underscore_dash, 20, ANY),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED_JWT")],
    },
    Pattern {
        parts: &[
            Part::Mark(0),
            Part::Either(&[
                &[Part::Text("postgres")],
                &[Part::Text("postgresql")],
                &[Part::Text("mongodb")],
                &[Part::Text("mysql")],
                &[Part::Text("redis")],
            ]),
            Part::Text("://"),
            Part::Run(host_part, 1, ANY),
            Part::Text(":"),
            Part::Mark(1),
            Part::Run(password_part, 8, ANY),
            Part::Mark(2),
            Part::Text("@"),
            Part::Mark(3),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED"), Out::Group(1)],
    },
    Pattern {
        parts: &[
            Part::Boundary,
            Part::Run(digit, 8, 10),
            Part::Text(":"),
            Part::Run(alnum_underscore_dash, 35, 35),
            Part::Boundary,
        ],
        replacement: &[Out::Text("REDACTED_TELEGRAM")],
    },
    prefixed!(
        [
            Part::Text("ssh-"),
            Part::Either(&[
                &[Part::Text("rsa")],
                &[Part::Text("ed25519")],
                &[Part::Text("ecdsa")]
            ]),
            Part::Text(" ")
        ],
        Part::Run(base64_padded, 100, ANY)
    ),
    Pattern {
        parts: &[
            Part::NotAfter(name_prefix),
            Part::Mark(0),
            Part::Either(&[&[Part::Text("export"), Part::Run(space, 1, ANY)], &[]]),
            Part::Either(SECRET_NAMES),
            Part::Run(space, 0, ANY),
            Part::Text("="),
            Part::Run(space, 0, ANY),
            Part::Run(quote, 0, 1),
            Part::Mark(1),
            Part::NotBefore(PLACEHOLDERS),
            Part::Run(value_body, 8, ANY),
            Part::Mark(2),
            Part::Run(quote, 0, 1),
            Part::Mark(3),
        ],
        replacement: &[Out::Group(0), Out::Text("REDACTED"), Out::Group(1)],
    },
    Pattern {
        parts: &[
            Part::Either(ENCODED_KEY_HEADERS),
            Part::Run(base64, 16, ANY),
            Part::Run(equals, 0, 2),
        ],
        replacement: &[Out::Text("REDACTED_BASE64_PRIVATE_KEY")],
    },
];

fn redact_line(line: &str) -> String {
    PATTERNS
        .iter()
        .fold(line.chars().collect(), replace)
        .into_iter()
        .collect()
}

/// Whether the line holds `-----<edge> <label> PRIVATE KEY-----`.
fn marks_key(line: &str, edge: &str) -> bool {
    let start = format!("-----{edge} ");
    line.match_indices(&start).any(|(index, _)| {
        let rest = &line[index + start.len()..];
        let label = rest
            .find(|c: char| !(c.is_ascii_uppercase() || c == ' '))
            .unwrap_or(rest.len());
        rest[..label]
            .match_indices(" PRIVATE KEY")
            .any(|(at, found)| at > 0 && rest[at + found.len()..].starts_with("-----"))
    })
}

/// Copies `input` to `output` redacted, a line at a time, line endings untouched. A private key block keeps its first and last lines; one with no end is copied as it was. Input that is not UTF-8 is an error.
pub fn clean(input: &mut impl BufRead, output: &mut impl Write) -> io::Result<()> {
    let mut block: Vec<String> = Vec::new();
    let mut raw = String::new();
    loop {
        raw.clear();
        if input.read_line(&mut raw)? == 0 {
            break;
        }
        if !block.is_empty() {
            if marks_key(&raw, "END") {
                write!(output, "{}REDACTED\n{raw}", block[0])?;
                block.clear();
            } else {
                block.push(raw.clone());
            }
            continue;
        }
        if marks_key(&raw, "BEGIN") {
            block.push(raw.clone());
            continue;
        }
        let line = raw.strip_suffix('\n').unwrap_or(&raw);
        output.write_all(redact_line(line).as_bytes())?;
        output.write_all(&raw.as_bytes()[line.len()..])?;
    }
    for line in block {
        output.write_all(line.as_bytes())?;
    }
    Ok(())
}

/// Exits once git, which started the filter, is gone. A killed git can leave the pipe's write end open in another process, so no end of file arrives and the filter would wait for ever.
#[cfg(unix)]
pub fn exit_when_orphaned() {
    const INIT: u32 = 1;
    let parent = std::os::unix::process::parent_id();
    if parent == INIT {
        return;
    }
    std::thread::spawn(move || {
        while std::os::unix::process::parent_id() == parent {
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
        std::process::exit(0);
    });
}

/// Windows does not reparent an orphan, so there is no change of parent to watch.
#[cfg(not(unix))]
pub fn exit_when_orphaned() {}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleaned(input: &str) -> String {
        let mut output = Vec::new();
        clean(&mut input.as_bytes(), &mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    // Every secret-shaped value is assembled from pieces, so this file holds none.
    fn filler(length: usize) -> String {
        "a1B2".chars().cycle().take(length).collect()
    }

    #[test]
    fn prefixed_tokens_keep_their_prefix() {
        for (prefix, length) in [
            (["gh", "o_"], 36),
            (["cf", "ut_"], 32),
            (["sk-", "ant-"], 8),
            (["npm", "_"], 36),
            (["Bear", "er "], 40),
            (["glp", "at-"], 20),
        ] {
            let prefix = prefix.concat();
            let input = format!("x {prefix}{} y\n", filler(length));
            assert_eq!(
                cleaned(&input),
                format!("x {prefix}REDACTED y\n"),
                "{prefix}"
            );
            let short = format!("x {prefix}{}\n", filler(length - 1));
            assert_eq!(cleaned(&short), short, "{prefix}");
        }
    }

    #[test]
    fn a_boundary_keeps_a_longer_identifier() {
        let inside = format!("shelf{}{}", "_", filler(30));
        assert_eq!(cleaned(&inside), inside);
    }

    #[test]
    fn an_environment_assignment_is_redacted_and_a_property_write_is_not() {
        let name = ["AUTH_", "TOKEN"].concat();
        let value = filler(12);
        assert_eq!(
            cleaned(&format!("export {name}=\"{value}\"")),
            format!("export {name}=\"REDACTED\"")
        );
        for kept in [
            format!("env.{name} = params.provider.token;"),
            format!("{name}=your-token-here"),
            format!("MY_{name}={value}"),
        ] {
            assert_eq!(cleaned(&kept), kept);
        }
    }

    #[test]
    fn a_connection_string_loses_its_password() {
        let input = format!("redis://user:{}@host", filler(12));
        assert_eq!(cleaned(&input), "redis://user:REDACTED@host");
    }

    #[test]
    fn a_key_block_keeps_only_its_edges_and_an_unfinished_one_is_kept() {
        let begin = ["-----BEGIN RSA ", "PRIVATE KEY-----"].concat();
        let end = ["-----END RSA ", "PRIVATE KEY-----"].concat();
        assert_eq!(
            cleaned(&format!("a\n{begin}\nMIIE\nmore\n{end}\nb")),
            format!("a\n{begin}\nREDACTED\n{end}\nb")
        );
        let unfinished = format!("{begin}\nMIIE\n");
        assert_eq!(cleaned(&unfinished), unfinished);
    }

    #[test]
    fn line_endings_are_left_as_they_are() {
        assert_eq!(cleaned("a\r\nb\rc"), "a\r\nb\rc");
    }

    #[test]
    fn cleaning_clean_text_changes_nothing() {
        let input = format!(
            "AIza{}\n{}{}",
            filler(34),
            ["sk-", "ant-"].concat(),
            filler(20)
        );
        let once = cleaned(&input);
        assert_eq!(cleaned(&once), once);
    }

    #[test]
    fn text_that_is_not_utf8_is_refused() {
        let mut output = Vec::new();
        assert!(clean(&mut [0xff, b'\n'].as_slice(), &mut output).is_err());
    }
}
