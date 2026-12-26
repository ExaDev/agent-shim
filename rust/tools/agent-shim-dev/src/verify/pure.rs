//! The pure half of the verification: which Claude Code releases are newer than the verified ones, which registry package carries a release's binary for a platform, whether a downloaded tarball is the one the registry describes, what each lab check expects of a verb's answer, and how the verified versions are written into the gate and its document.

use std::cmp::Ordering;

use agent_shim_net::x509::{decode_base64url, sha512};
use serde_json::Value;

use crate::js;
use crate::lab::pure::Route;

/// The package Claude Code is published as; its per-platform binaries are its optional dependencies, each named after it with the platform appended.
pub const CLAUDE_CODE_PACKAGE: &str = "@anthropic-ai/claude-code";

/// The parts of a plain release version (`major.minor.patch` with no leading zeros): prereleases and builds are never candidates.
fn release_parts(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<&str> = version.split('.').collect();
    let parts: [&str; 3] = parts.try_into().ok()?;
    let plain = |part: &str| {
        let canonical = part == "0" || !part.starts_with('0');
        (canonical && !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    };
    Some([plain(parts[0])?, plain(parts[1])?, plain(parts[2])?])
}

pub fn is_release_version(version: &str) -> bool {
    release_parts(version).is_some()
}

/// Orders two release versions numerically, part by part.
pub fn compare(left: &str, right: &str) -> Ordering {
    release_parts(left).cmp(&release_parts(right))
}

/// `verified` with `added` in it, oldest first, each version once.
pub fn with_versions(verified: &[String], added: &[String]) -> Vec<String> {
    let mut all: Vec<String> = verified.iter().chain(added).cloned().collect();
    all.sort_by(|a, b| compare(a, b));
    all.dedup();
    all
}

/// The newest of the verified versions, failing on an empty list.
pub fn newest<'a>(verified: &[&'a str]) -> Result<&'a str, String> {
    verified
        .iter()
        .copied()
        .max_by(|a, b| compare(a, b))
        .ok_or_else(|| {
            "the verified versions list is empty, so there is nothing to be newer than".to_owned()
        })
}

/// The published release versions newer than every verified one, oldest first: what a scheduled run verifies.
pub fn newer_than_verified(published: &[String], verified: &[&str]) -> Result<Vec<String>, String> {
    let newest = newest(verified)?;
    let mut newer: Vec<String> = published
        .iter()
        .filter(|version| {
            is_release_version(version) && compare(version, newest) == Ordering::Greater
        })
        .cloned()
        .collect();
    newer.sort_by(|a, b| compare(a, b));
    Ok(newer)
}

/// The optional dependency of the main package that carries the binary for a platform, named with Node's names for the operating system and architecture (`@anthropic-ai/claude-code-linux-x64-musl` and kin).
pub fn binary_package_name(os: &str, arch: &str, musl: bool) -> String {
    let os = match os {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let libc = if musl { "-musl" } else { "" };
    format!("{CLAUDE_CODE_PACKAGE}-{os}-{arch}{libc}")
}

/// The registry document for one version of a package: the scope's slash is encoded, as the registry's own URLs encode it.
pub fn version_url(registry: &str, package: &str, version: &str) -> String {
    format!("{}/{version}", package_url(registry, package))
}

/// The registry document listing every version of a package.
pub fn package_url(registry: &str, package: &str) -> String {
    format!("{registry}/{}", package.replacen('/', "%2f", 1))
}

/// What a registry version document says about its tarball: where it is and the subresource integrity string it must match.
pub fn tarball(document: &Value) -> Result<(&str, &str), String> {
    let field = |name: &str| document.get("dist")?.get(name)?.as_str();
    field("tarball")
        .zip(field("integrity"))
        .ok_or_else(|| "the registry's version document names no tarball and integrity".to_owned())
}

/// The version names in a registry package document.
pub fn published_versions(document: &Value) -> Result<Vec<String>, String> {
    document
        .get("versions")
        .and_then(Value::as_object)
        .map(|versions| versions.keys().cloned().collect())
        .ok_or_else(|| "the registry's package document lists no versions".to_owned())
}

/// Whether `bytes` match a subresource integrity string, by its sha512 entry: the algorithm the registry publishes for every tarball. A string with no sha512 entry matches nothing.
pub fn matches_integrity(integrity: &str, bytes: &[u8]) -> bool {
    let digest = sha512(bytes);
    integrity
        .split_whitespace()
        .filter_map(|entry| entry.strip_prefix("sha512-"))
        .any(|expected| decode_base64url(expected).is_ok_and(|expected| expected == digest))
}

/// The text of `current` with the part between `before` and the next `after` replaced.
fn replace_between(current: &str, before: &str, after: &str, with: &str) -> Option<String> {
    let start = current.find(before)? + before.len();
    let end = start + current[start..].find(after)?;
    Some(format!("{}{with}{}", &current[..start], &current[end..]))
}

fn quoted(versions: &[String]) -> Vec<String> {
    versions
        .iter()
        .map(|version| js::stringify(&Value::from(version.as_str())))
        .collect()
}

/// The source of `src/supervise/verifiedVersions.ts` with `versions` as the list.
pub fn typescript_source(current: &str, versions: &[String]) -> Result<String, String> {
    replace_between(
        current,
        "export const RC_SESSION_COMMAND_VERIFIED_VERSIONS: readonly string[] = [",
        "];",
        &quoted(versions).join(", "),
    )
    .ok_or_else(|| "src/supervise/verifiedVersions.ts no longer declares RC_SESSION_COMMAND_VERIFIED_VERSIONS as one array literal".to_owned())
}

/// The widest line rustfmt writes, and the widest array it keeps on one line.
const LINE_WIDTH: usize = 100;
const ARRAY_WIDTH: usize = 60;
/// The longest element rustfmt packs several of to a line.
const SHORT_ELEMENT: usize = 10;

/// An array of string literals as rustfmt writes it after `prefix`, with its closing semicolon.
fn rust_array(prefix: &str, items: &[String]) -> String {
    let flat = format!("[{}];", items.join(", "));
    if flat.len() <= ARRAY_WIDTH + 1 {
        return if prefix.len() + flat.len() <= LINE_WIDTH {
            format!("{prefix}{flat}")
        } else {
            format!("{}\n    {flat}", prefix.trim_end())
        };
    }
    let mut lines: Vec<String> = Vec::new();
    let packed = items.iter().all(|item| item.len() <= SHORT_ELEMENT);
    for item in items {
        match lines.last_mut() {
            Some(line) if packed && line.len() + item.len() + 2 <= LINE_WIDTH => {
                line.push(' ');
                line.push_str(item);
                line.push(',');
            }
            _ => lines.push(format!("    {item},")),
        }
    }
    format!("{prefix}[\n{}\n];", lines.join("\n"))
}

/// The source of the Rust gate (`version_discovery.rs`) with `versions` as the list, left as rustfmt writes it.
pub fn rust_source(current: &str, versions: &[String]) -> Result<String, String> {
    const DECLARATION: &str = "pub const RC_SESSION_COMMAND_VERIFIED_VERSIONS: [&str; ";
    let missing = || {
        "version_discovery.rs no longer declares RC_SESSION_COMMAND_VERIFIED_VERSIONS as one array literal".to_owned()
    };
    let start = current.find(DECLARATION).ok_or_else(missing)?;
    let end = start + current[start..].find("];\n").ok_or_else(missing)? + 2;
    let prefix = format!("{DECLARATION}{}] = ", versions.len());
    Ok(format!(
        "{}{}{}",
        &current[..start],
        rust_array(&prefix, &quoted(versions)),
        &current[end..]
    ))
}

/// `docs/rc-slash-commands.md` with its supported versions sentence naming `versions`.
pub fn document_with_versions(current: &str, versions: &[String]) -> Result<String, String> {
    let in_prose = match versions.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => versions.join(""),
    };
    let changed = replace_between(
        current,
        "## Supported versions\n\nThe goal, compaction and turn verbs are verified on Claude Code ",
        " (",
        &in_prose,
    );
    changed.ok_or_else(|| "docs/rc-slash-commands.md no longer opens its supported versions section with the sentence naming the verified versions".to_owned())
}

/// The request ids in `frontdoor rc pending --json`'s answer, failing on an answer of another shape.
pub fn pending_request_ids(answer: &Value) -> Result<Vec<String>, String> {
    answer
        .get("pending")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            format!(
                "frontdoor rc pending answered no pending list: {}",
                js::stringify(answer)
            )
        })?
        .iter()
        .map(|request| {
            request
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    format!(
                        "a pending request names no request id: {}",
                        js::stringify(request)
                    )
                })
        })
        .collect()
}

/// The goal conditions the checks set: the second replaces the first, and the one the peer's `/goal` in [`LAB_CHECKS`] names, which must never be set.
pub const FIRST_CONDITION: &str = "the lab's first check holds";
pub const SECOND_CONDITION: &str = "the lab's second check holds";
/// The text of the person's turn the checks put into the session.
const TURN_TEXT: &str = "the lab's turn check";
/// The instructions the second compaction carries.
const COMPACT_INSTRUCTIONS: &str = "keep the lab's checks";

/// What a check's answer must be, besides naming the route the lab brought the session up on.
#[derive(Clone, Copy, Debug)]
pub enum Expect {
    /// The uuid of the user entry the turn recorded.
    Turn,
    /// The session's goal condition, or no goal.
    Goal(Option<&'static str>),
    Set {
        condition: &'static str,
        superseded: Option<&'static str>,
    },
    Cleared(&'static str),
    /// A manual boundary on the self-hosted route.
    Compact,
    /// A `send`, whose answer is not judged: the step after it is.
    Unjudged,
}

/// One step of a route's checks: the `frontdoor rc` arguments (`--session <id>` is added) and what its answer must be.
pub struct LabCheck {
    pub name: &'static str,
    pub args: &'static [&'static str],
    pub expect: Expect,
}

/// The checks the manual procedure in `docs/rc-slash-commands.md` ran on every route, in order.
pub const LAB_CHECKS: [LabCheck; 10] = [
    LabCheck {
        name: "turn",
        args: &["turn", "--text", TURN_TEXT],
        expect: Expect::Turn,
    },
    LabCheck {
        name: "goal get, none set",
        args: &["goal", "get"],
        expect: Expect::Goal(None),
    },
    LabCheck {
        name: "goal set",
        args: &["goal", "set", "--condition", FIRST_CONDITION],
        expect: Expect::Set {
            condition: FIRST_CONDITION,
            superseded: None,
        },
    },
    LabCheck {
        name: "goal get, set",
        args: &["goal", "get"],
        expect: Expect::Goal(Some(FIRST_CONDITION)),
    },
    LabCheck {
        name: "goal set, replacing",
        args: &["goal", "set", "--condition", SECOND_CONDITION],
        expect: Expect::Set {
            condition: SECOND_CONDITION,
            superseded: Some(FIRST_CONDITION),
        },
    },
    LabCheck {
        name: "goal clear",
        args: &["goal", "clear"],
        expect: Expect::Cleared(SECOND_CONDITION),
    },
    LabCheck {
        name: "compact",
        args: &["compact"],
        expect: Expect::Compact,
    },
    LabCheck {
        name: "compact with instructions",
        args: &["compact", "--instructions", COMPACT_INSTRUCTIONS],
        expect: Expect::Compact,
    },
    LabCheck {
        name: "a peer's /goal through send",
        args: &["send", "--text", "/goal a peer's goal that must not be set"],
        expect: Expect::Unjudged,
    },
    LabCheck {
        name: "goal get, after a peer's /goal",
        args: &["goal", "get"],
        expect: Expect::Goal(None),
    },
];

/// A value as `JSON.stringify` shows it in a message, `undefined` for one that is absent.
fn shown(value: Option<&Value>) -> String {
    value.map_or_else(|| "undefined".to_owned(), js::stringify)
}

/// The difference between an answer's field and what it should be.
fn field(answer: &Value, name: &str, expected: &Value) -> Option<String> {
    let actual = answer.get(name);
    (actual != Some(expected)).then(|| {
        format!(
            "{name} is {}, expected {}",
            shown(actual),
            js::stringify(expected)
        )
    })
}

fn goal(answer: &Value, expected: Option<&str>) -> Option<String> {
    let goal = answer.get("goal");
    let actual = match goal {
        Some(object @ Value::Object(_)) => object.get("condition"),
        other => other,
    };
    let holds = match expected {
        Some(condition) => actual.and_then(Value::as_str) == Some(condition),
        None => actual == Some(&Value::Null),
    };
    let wanted = expected.map_or_else(
        || "none".to_owned(),
        |condition| format!("the condition {}", js::stringify(&Value::from(condition))),
    );
    (!holds).then(|| format!("goal is {}, expected {wanted}", shown(goal)))
}

/// The difference in words between a verb's answer and what the check expects, or `None` when the answer is right.
pub fn judge(expect: Expect, answer: &Value, route: Route) -> Option<String> {
    if matches!(expect, Expect::Unjudged) {
        return None;
    }
    if !answer.is_object() {
        return Some(format!(
            "the answer is not an object: {}",
            js::stringify(answer)
        ));
    }
    let text = |value: &str| Value::from(value);
    let on_route = field(answer, "route", &text(route.as_str()));
    on_route.or_else(|| match expect {
        Expect::Turn => {
            let uuid = answer.get("uuid");
            (!uuid
                .and_then(Value::as_str)
                .is_some_and(|uuid| !uuid.is_empty()))
            .then(|| {
                format!(
                    "uuid is {}, expected the recorded user entry's",
                    shown(uuid)
                )
            })
        }
        Expect::Goal(expected) => goal(answer, expected),
        Expect::Set {
            condition,
            superseded,
        } => field(answer, "condition", &text(condition))
            .or_else(|| field(answer, "superseded", &superseded.map_or(Value::Null, text))),
        Expect::Cleared(condition) => field(answer, "cleared", &text(condition)),
        Expect::Compact if route == Route::SelfHosted => field(answer, "trigger", &text("manual")),
        Expect::Compact | Expect::Unjudged => None,
    })
}

/// One check's outcome on one route: `difference` is `None` when it passed.
#[derive(Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub route: Route,
    pub name: String,
    pub difference: Option<String>,
}

/// The report a run prints: one line per check, the differing ones named with what differed, and the verdict last.
pub fn report(version: &str, results: &[CheckResult]) -> Vec<String> {
    let failed = results
        .iter()
        .filter(|result| result.difference.is_some())
        .count();
    let verdict = if failed == 0 {
        format!("Claude Code {version}: every check passed")
    } else {
        format!(
            "Claude Code {version}: {failed} of {} checks differed",
            results.len()
        )
    };
    results
        .iter()
        .map(|result| {
            let route = result.route.as_str();
            match &result.difference {
                None => format!("pass    {route}: {}", result.name),
                Some(difference) => format!("DIFFERS {route}: {}: {difference}", result.name),
            }
        })
        .chain([verdict])
        .collect()
}

#[cfg(test)]
mod tests {
    use agent_shim_core::version_discovery::RC_SESSION_COMMAND_VERIFIED_VERSIONS;
    use serde_json::json;

    use super::*;

    const PEER: &str = "a peer's goal that must not be set";

    fn owned(versions: &[&str]) -> Vec<String> {
        versions.iter().map(|&v| v.to_owned()).collect()
    }

    #[test]
    fn candidates_are_the_plain_releases_newer_than_the_newest_verified_compared_by_number() {
        let published = owned(&[
            "2.1.9",
            "2.1.10",
            "2.1.100",
            "2.1.11-beta.1",
            "2.2.0",
            "2.0.999",
            "2.1.8",
            "2.01.1",
        ]);
        assert_eq!(
            newer_than_verified(&published, &["2.1.8", "2.1.9"]).unwrap(),
            owned(&["2.1.10", "2.1.100", "2.2.0"])
        );
        assert_eq!(
            newer_than_verified(&owned(&["2.1.1", "2.1.2"]), &["2.1.2", "2.1.1"]).unwrap(),
            owned(&[])
        );
        assert!(
            newer_than_verified(&published, &[])
                .unwrap_err()
                .contains("empty")
        );
        assert_eq!(newest(&["2.1.100", "2.1.99"]), Ok("2.1.100"));
        assert_eq!(
            with_versions(
                &owned(&["2.1.325", "2.1.319"]),
                &owned(&["2.1.326", "2.1.325", "2.1.400"])
            ),
            owned(&["2.1.319", "2.1.325", "2.1.326", "2.1.400"])
        );
    }

    #[test]
    fn a_releases_binary_is_looked_up_and_checked_against_the_registry() {
        assert_eq!(
            binary_package_name("macos", "aarch64", false),
            "@anthropic-ai/claude-code-darwin-arm64"
        );
        assert_eq!(
            binary_package_name("linux", "x86_64", true),
            "@anthropic-ai/claude-code-linux-x64-musl"
        );
        assert_eq!(
            version_url("https://registry.example", "@scope/name-linux-x64", "1.2.3"),
            "https://registry.example/@scope%2fname-linux-x64/1.2.3"
        );
        assert_eq!(
            package_url("https://registry.example", "@scope/name"),
            "https://registry.example/@scope%2fname"
        );
        let document = json!({"dist": {"tarball": "t", "integrity": "i"}});
        assert_eq!(tarball(&document), Ok(("t", "i")));
        assert!(
            tarball(&json!({"dist": {"tarball": "t"}}))
                .unwrap_err()
                .contains("no tarball and integrity")
        );
        assert_eq!(
            published_versions(&json!({"versions": {"2.1.1": {}, "2.1.2": {}}})).unwrap(),
            owned(&["2.1.1", "2.1.2"])
        );
        assert!(
            published_versions(&json!({"name": "x"}))
                .unwrap_err()
                .contains("no versions")
        );
        let sri = |bytes: &[u8]| format!("sha512-{}", js::base64(&sha512(bytes)));
        assert!(matches_integrity(&sri(b"tarball"), b"tarball"));
        assert!(matches_integrity(
            &format!("sha1-abc {}", sri(b"tarball")),
            b"tarball"
        ));
        assert!(!matches_integrity(&sri(b"other"), b"tarball"));
        assert!(!matches_integrity("sha1-abc", b"tarball"));
    }

    #[test]
    fn the_rust_list_is_rewritten_as_rustfmt_writes_it() {
        let source = include_str!("../../../../crates/agent-shim-core/src/version_discovery.rs");
        let held = owned(&RC_SESSION_COMMAND_VERIFIED_VERSIONS);
        assert_eq!(rust_source(source, &held).unwrap(), source);
        let more = with_versions(&held, &owned(&["9.9.9"]));
        let changed = rust_source(source, &more).unwrap();
        assert!(
            changed.contains(&format!("[&str; {}] = [\n", more.len()))
                && changed.contains("\"9.9.9\",\n];\n"),
            "{changed}"
        );
        let one = "pub const RC_SESSION_COMMAND_VERIFIED_VERSIONS: [&str; 1] = [\"1.0.0\"];\n";
        assert_eq!(rust_source(one, &owned(&["1.0.0"])).unwrap(), one);
        assert!(rust_source("pub const OTHER: [&str; 0] = [];\n", &held).is_err());
    }

    #[test]
    fn the_typescript_list_and_the_document_name_the_versions() {
        let source = "/** doc */\nexport const RC_SESSION_COMMAND_VERIFIED_VERSIONS: readonly string[] = [\"2.1.319\"];\n";
        assert_eq!(
            typescript_source(source, &owned(&["2.1.319", "2.1.326"])).unwrap(),
            source.replace("\"2.1.319\"", "\"2.1.319\", \"2.1.326\"")
        );
        assert!(
            typescript_source("export const OTHER = [];", &owned(&["1.0.0"]))
                .unwrap_err()
                .contains("array literal")
        );
        let document = "# Title\n\n## Supported versions\n\nThe goal, compaction and turn verbs are verified on Claude Code 2.1.319 and 2.1.325 (`X`). More.\n";
        assert_eq!(
            document_with_versions(document, &owned(&["2.1.319", "2.1.325", "2.1.326"])).unwrap(),
            document.replace("2.1.319 and 2.1.325", "2.1.319, 2.1.325 and 2.1.326")
        );
        assert_eq!(
            document_with_versions(document, &owned(&["2.1.319"])).unwrap(),
            document.replace("2.1.319 and 2.1.325", "2.1.319")
        );
        assert!(
            document_with_versions("# Title\n", &owned(&["1.0.0"]))
                .unwrap_err()
                .contains("supported versions")
        );
    }

    fn check(name: &str) -> Expect {
        LAB_CHECKS.iter().find(|c| c.name == name).unwrap().expect
    }

    #[test]
    fn the_checks_run_the_documented_sequence_and_pass_a_verified_versions_answers() {
        let verbs: Vec<String> = LAB_CHECKS
            .iter()
            .map(|c| c.args[..c.args.len().min(2)].join(" "))
            .collect();
        assert_eq!(
            verbs,
            [
                "turn --text",
                "goal get",
                "goal set",
                "goal get",
                "goal set",
                "goal clear",
                "compact",
                "compact --instructions",
                "send --text",
                "goal get"
            ]
        );
        assert_eq!(LAB_CHECKS[8].args[2], format!("/goal {PEER}"));
        for route in Route::ALL {
            let trigger = if route == Route::SelfHosted {
                "manual"
            } else {
                "plugin"
            };
            let on = |mut answer: Value| {
                answer["route"] = json!(route.as_str());
                answer
            };
            for (name, answer) in [
                ("turn", json!({"uuid": "u-1"})),
                ("goal get, none set", json!({"goal": null})),
                (
                    "goal set",
                    json!({"condition": FIRST_CONDITION, "superseded": null}),
                ),
                (
                    "goal get, set",
                    json!({"goal": {"condition": FIRST_CONDITION, "iterations": 0}}),
                ),
                (
                    "goal set, replacing",
                    json!({"condition": SECOND_CONDITION, "superseded": FIRST_CONDITION}),
                ),
                ("goal clear", json!({"cleared": SECOND_CONDITION})),
                ("compact", json!({"trigger": trigger})),
                ("goal get, after a peer's /goal", json!({"goal": null})),
            ] {
                assert_eq!(judge(check(name), &on(answer), route), None, "{name}");
            }
        }
    }

    #[test]
    fn a_differing_answer_is_named() {
        let judged = |name: &str, answer: Value, route| {
            judge(check(name), &answer, route).unwrap_or_default()
        };
        assert_eq!(
            judged(
                "turn",
                json!({"route": "self-hosted", "uuid": "u"}),
                Route::Launched
            ),
            "route is \"self-hosted\", expected \"launched\""
        );
        assert_eq!(
            judged("turn", json!({"route": "launched"}), Route::Launched),
            "uuid is undefined, expected the recorded user entry's"
        );
        assert_eq!(
            judged(
                "goal get, after a peer's /goal",
                json!({"route": "launched", "goal": {"condition": PEER, "iterations": 0}}),
                Route::Launched
            ),
            format!("goal is {{\"condition\":\"{PEER}\",\"iterations\":0}}, expected none")
        );
        assert_eq!(
            judged(
                "goal set, replacing",
                json!({"route": "launched", "condition": SECOND_CONDITION, "superseded": null}),
                Route::Launched
            ),
            format!("superseded is null, expected \"{FIRST_CONDITION}\"")
        );
        assert_eq!(
            judged(
                "compact",
                json!({"route": "self-hosted", "trigger": "auto"}),
                Route::SelfHosted
            ),
            "trigger is \"auto\", expected \"manual\""
        );
        assert_eq!(
            judged("goal get, none set", json!("not json"), Route::Launched),
            "the answer is not an object: \"not json\""
        );
    }

    #[test]
    fn a_pending_list_and_the_report_are_read_and_written() {
        assert_eq!(
            pending_request_ids(&json!({"pending": [{"requestId": "r1"}, {"requestId": "r2"}]}))
                .unwrap(),
            owned(&["r1", "r2"])
        );
        assert!(
            pending_request_ids(&json!({}))
                .unwrap_err()
                .contains("no pending list")
        );
        assert!(
            pending_request_ids(&json!({"pending": [{"sessionId": "s"}]}))
                .unwrap_err()
                .contains("no request id")
        );
        let result = |name: &str, difference: Option<&str>| CheckResult {
            route: Route::Launched,
            name: name.to_owned(),
            difference: difference.map(str::to_owned),
        };
        assert_eq!(
            report(
                "9.9.9",
                &[
                    result("turn", None),
                    result("compact", Some("trigger is \"auto\""))
                ]
            ),
            [
                "pass    launched: turn",
                "DIFFERS launched: compact: trigger is \"auto\"",
                "Claude Code 9.9.9: 1 of 2 checks differed"
            ]
        );
        assert_eq!(
            report("9.9.9", &[result("turn", None)]).last().unwrap(),
            "Claude Code 9.9.9: every check passed"
        );
    }
}
