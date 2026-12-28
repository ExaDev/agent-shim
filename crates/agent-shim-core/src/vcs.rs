//! The version control status of the session's working directory: git's or Jujutsu's, never both.

use std::path::Path;

use crate::ports::{EntryKind, Ports};
use crate::sanitise::sanitise_display_text;

const GIT: &str = "git";
/// `git status --porcelain=v2` and `diff --numstat` separate fields with a space or a tab and end each record with NUL under `-z`, so that a path is never quoted.
const NUL: char = '\0';
/// The branch name `git rev-parse --abbrev-ref` prints for a detached HEAD, and the one `status --branch` prints.
const DETACHED_ABBREV: &str = "HEAD";
const DETACHED_HEAD: &str = "(detached)";
/// The object name `status --branch` prints before the first commit.
const NO_COMMIT_YET: &str = "(initial)";
/// The leading fields of a `status --porcelain=v2` entry before its path: an ordinary entry has eight, a rename or copy nine and an unmerged one ten.
const ORDINARY_LEADING_FIELDS: usize = 8;
const RENAMED_LEADING_FIELDS: usize = 9;
const UNMERGED_LEADING_FIELDS: usize = 10;

const JJ: &str = "jj";
/// The most directories walked upwards looking for a repository: a real tree is far shallower, and the bound ends a walk through a cyclic or pathological link.
const MAX_WALK_DEPTH: usize = 64;
/// The most characters of a bookmark or change id drawn, counted in code points so that a cut never leaves half a surrogate pair.
const MAX_LABEL_CODE_POINTS: usize = 64;
const FIELD_SEPARATOR: char = '\u{1f}';
const BOOKMARK_SEPARATOR: char = '\u{1e}';
const FIELD_COUNT: usize = 4;

/// Lines added and removed, as `git diff --numstat` counts them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineDiff {
    pub added: f64,
    pub deleted: f64,
}

/// How the working tree has changed a tracked file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Modified,
    Added,
    Deleted,
}

/// A tracked file the working tree has changed, as the `gitFiles` row draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct ChangedFile {
    pub basename: String,
    pub kind: ChangeKind,
    /// The file's own lines added and removed, when they were asked for and counted.
    pub lines: Option<LineDiff>,
}

/// The changed tracked files, most recently modified first, and how many untracked files there are.
#[derive(Clone, Debug, PartialEq)]
pub struct ChangedFiles {
    pub tracked: Vec<ChangedFile>,
    pub untracked: usize,
}

/// Which version control a status comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcsKind {
    Git,
    Jj,
}

impl VcsKind {
    /// The name the segment writes before the parenthesis.
    pub fn name(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Jj => "jj",
        }
    }
}

/// What the statusline knows of the working directory's version control.
#[derive(Clone, Debug, PartialEq)]
pub struct VcsStatus {
    pub kind: VcsKind,
    /// The branch (git) or first bookmark (Jujutsu), else a tag, the abbreviated commit of a detached HEAD, or the change id.
    pub branch: String,
    /// Whether `branch` is the abbreviated commit of a detached HEAD that no tag names, which the segment says in words.
    pub detached: bool,
    pub dirty: bool,
    /// Whether the working-copy commit has an unresolved conflict; always false for git, whose conflicts are files.
    pub conflict: bool,
    /// Commits ahead of and behind the upstream; zero when there is none, and always zero for Jujutsu.
    pub ahead: f64,
    pub behind: f64,
    /// The total lines changed against HEAD, when asked for and the tree is dirty.
    pub line_diff: Option<LineDiff>,
    /// The changed tracked files and the untracked count, when asked for.
    pub files: Option<ChangedFiles>,
}

/// What a read of git must bring back, so that a refresh runs only the commands the settings need.
#[derive(Clone, Copy, Debug)]
pub struct GitQuery {
    /// Whether the working tree is read: its dirtiness, and the upstream's ahead and behind counts. Without it only the branch is read.
    pub working_tree: bool,
    /// Whether the changed files are listed.
    pub files: bool,
    /// Whether the lines changed are counted, in total and per file.
    pub line_diff: bool,
}

/// How `status` classifies an entry's two-letter code for the `gitFiles` row, with anything else (a type change, an unmerged path) counted as dirty only.
fn kind_of_code(code: &str) -> Option<ChangeKind> {
    let mut letters = code.chars();
    let index = letters.next();
    let work_tree = letters.next();
    if index == Some('A') {
        return Some(ChangeKind::Added);
    }
    if index == Some('D') || work_tree == Some('D') {
        return Some(ChangeKind::Deleted);
    }
    if matches!(index, Some('M' | 'R' | 'C')) || work_tree == Some('M') {
        return Some(ChangeKind::Modified);
    }
    None
}

struct ParsedStatus {
    head: Option<String>,
    no_commit_yet: bool,
    ahead: f64,
    behind: f64,
    dirty: bool,
    tracked: Vec<(String, ChangeKind)>,
    untracked: usize,
}

/// `# branch.ab +A -B` as its two counts, or zero for both when the line is not that.
fn ahead_behind(field: &str) -> (f64, f64) {
    let counts = field
        .strip_prefix("# branch.ab +")
        .and_then(|rest| rest.split_once(" -"));
    match counts {
        Some((ahead, behind))
            if !ahead.is_empty()
                && !behind.is_empty()
                && ahead.bytes().all(|b| b.is_ascii_digit())
                && behind.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (ahead.parse().unwrap_or(0.0), behind.parse().unwrap_or(0.0))
        }
        _ => (0.0, 0.0),
    }
}

/// Reads the output of `git status --porcelain=v2 --branch -z`.
fn parse_status(output: &str) -> ParsedStatus {
    let fields: Vec<&str> = output.split(NUL).collect();
    let mut parsed = ParsedStatus {
        head: None,
        no_commit_yet: false,
        ahead: 0.0,
        behind: 0.0,
        dirty: false,
        tracked: Vec::new(),
        untracked: 0,
    };
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        index += 1;
        if field.is_empty() {
            continue;
        }
        if let Some(head) = field.strip_prefix("# branch.head ") {
            parsed.head = Some(head.to_owned());
        } else if let Some(oid) = field.strip_prefix("# branch.oid ") {
            parsed.no_commit_yet = oid == NO_COMMIT_YET;
        } else if field.starts_with("# branch.ab ") {
            (parsed.ahead, parsed.behind) = ahead_behind(field);
        } else if !field.starts_with("# ") {
            parsed.dirty = true;
            let parts: Vec<&str> = field.split(' ').collect();
            let code = parts.get(1).copied().unwrap_or("");
            if field.starts_with("? ") {
                parsed.untracked += 1;
            } else if field.starts_with("1 ") || field.starts_with("2 ") || field.starts_with("u ")
            {
                let leading = if field.starts_with("1 ") {
                    ORDINARY_LEADING_FIELDS
                } else if field.starts_with("2 ") {
                    RENAMED_LEADING_FIELDS
                } else {
                    UNMERGED_LEADING_FIELDS
                };
                if let Some(kind) = kind_of_code(code) {
                    parsed
                        .tracked
                        .push((parts.get(leading..).unwrap_or(&[]).join(" "), kind));
                }
                // A rename or copy is followed by its source path as a field of its own.
                if field.starts_with("2 ") {
                    index += 1;
                }
            }
        }
    }
    parsed
}

/// A count git wrote as JavaScript's `Number` reads it, which is whole only for digits (an empty text is zero, and the `-` of a binary file is not a number).
fn whole_count(text: &str) -> Option<f64> {
    if text.is_empty() {
        return Some(0.0);
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

struct Numstat {
    total: LineDiff,
    by_path: Vec<(String, LineDiff)>,
}

/// Reads the output of `git diff --numstat -z HEAD` into the total and each file's lines, keyed by the file's current path. A binary file has no line counts and is left out.
fn parse_numstat(output: &str) -> Numstat {
    let fields: Vec<&str> = output.split(NUL).collect();
    let mut by_path: Vec<(String, LineDiff)> = Vec::new();
    let (mut added, mut deleted) = (0.0, 0.0);
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        let mut pieces = field.split('\t');
        let (Some(added_text), Some(deleted_text), Some(path_text)) =
            (pieces.next(), pieces.next(), pieces.next())
        else {
            index += 1;
            continue;
        };
        // A rename is `added<TAB>deleted<TAB>` then the source and the destination as two more fields.
        let path = if path_text.is_empty() {
            fields.get(index + 2).copied()
        } else {
            Some(path_text)
        };
        if path_text.is_empty() {
            index += 2;
        }
        index += 1;
        let (Some(lines_added), Some(lines_deleted)) =
            (whole_count(added_text), whole_count(deleted_text))
        else {
            continue;
        };
        if let Some(path) = path {
            added += lines_added;
            deleted += lines_deleted;
            by_path.retain(|(known, _)| known != path);
            by_path.push((
                path.to_owned(),
                LineDiff {
                    added: lines_added,
                    deleted: lines_deleted,
                },
            ));
        }
    }
    Numstat {
        total: LineDiff { added, deleted },
        by_path,
    }
}

/// What a detached HEAD is called: the tag that points at it exactly, else its abbreviated commit, marked as one so the segment can say it in words.
fn detached_name(ports: &dyn Ports, cwd: &str) -> Option<(String, bool)> {
    let tag = ports
        .run(GIT, &["describe", "--tags", "--exact-match", "HEAD"], cwd)
        .map(|text| text.trim().to_owned());
    if let Some(tag) = tag.filter(|tag| !tag.is_empty()) {
        return Some((tag, false));
    }
    let commit = ports
        .run(GIT, &["rev-parse", "--short", "HEAD"], cwd)?
        .trim()
        .to_owned();
    if commit.is_empty() {
        None
    } else {
        Some((commit, true))
    }
}

/// Changed files with the most recently modified first. The paths git prints are relative to the repository root, not to the working directory, so the root is asked for once; a file whose time cannot be read sorts last.
fn by_recency(
    ports: &dyn Ports,
    cwd: &str,
    files: Vec<(String, ChangeKind)>,
) -> Vec<(String, ChangeKind)> {
    let root = ports
        .run(GIT, &["rev-parse", "--show-toplevel"], cwd)
        .map(|text| text.trim().to_owned());
    let Some(root) = root.filter(|root| !root.is_empty()) else {
        return files;
    };
    let modified: Vec<f64> = files
        .iter()
        .map(|(path, _)| {
            ports
                .modified_at_ms(&format!("{root}/{path}"))
                .unwrap_or(0.0)
        })
        .collect();
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|&left, &right| {
        modified[right]
            .partial_cmp(&modified[left])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    order.into_iter().map(|at| files[at].clone()).collect()
}

/// The status of the git repository `cwd` is in, running the fewest git commands `query` allows: one for the branch alone; one for the branch, ahead and behind counts, dirtiness and changed files together; and one more for the lines changed, only when the tree is dirty.
pub fn read_git_status(ports: &dyn Ports, cwd: &str, query: GitQuery) -> Option<VcsStatus> {
    let status_of = |name: String,
                     detached: bool,
                     parsed: Option<&ParsedStatus>,
                     numstat: Option<&Numstat>,
                     files: Vec<(String, ChangeKind)>| VcsStatus {
        kind: VcsKind::Git,
        branch: sanitise_display_text(&name),
        detached,
        dirty: parsed.is_some_and(|parsed| parsed.dirty),
        conflict: false,
        ahead: parsed.map_or(0.0, |parsed| parsed.ahead),
        behind: parsed.map_or(0.0, |parsed| parsed.behind),
        line_diff: numstat.map(|numstat| numstat.total),
        files: if query.files {
            Some(ChangedFiles {
                tracked: files
                    .into_iter()
                    .map(|(path, kind)| ChangedFile {
                        basename: sanitise_display_text(path.rsplit('/').next().unwrap_or(&path)),
                        kind,
                        lines: numstat.and_then(|numstat| {
                            numstat
                                .by_path
                                .iter()
                                .find(|(known, _)| *known == path)
                                .map(|(_, lines)| *lines)
                        }),
                    })
                    .collect(),
                untracked: parsed.map_or(0, |parsed| parsed.untracked),
            })
        } else {
            None
        },
    };
    if !query.working_tree {
        let abbreviated = ports
            .run(GIT, &["rev-parse", "--abbrev-ref", "HEAD"], cwd)
            .map(|text| text.trim().to_owned());
        let head = if abbreviated.as_deref() == Some(DETACHED_ABBREV) {
            detached_name(ports, cwd)
        } else {
            abbreviated.map(|name| (name, false))
        };
        let (name, detached) = head.filter(|(name, _)| !name.is_empty())?;
        return Some(status_of(name, detached, None, None, Vec::new()));
    }
    let output = ports.run(
        GIT,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
        ],
        cwd,
    )?;
    let parsed = parse_status(&output);
    let head = if parsed.head.as_deref() == Some(DETACHED_HEAD) {
        detached_name(ports, cwd)
    } else {
        parsed.head.clone().map(|name| (name, false))
    };
    let (name, detached) = head.filter(|(name, _)| !name.is_empty())?;
    if parsed.no_commit_yet {
        return None;
    }
    let numstat = if query.line_diff && parsed.dirty {
        ports
            .run(
                GIT,
                &["--no-optional-locks", "diff", "--numstat", "-z", "HEAD"],
                cwd,
            )
            .map(|text| parse_numstat(&text))
    } else {
        None
    };
    let tracked = if query.files && !parsed.tracked.is_empty() {
        by_recency(ports, cwd, parsed.tracked.clone())
    } else {
        parsed.tracked.clone()
    };
    Some(status_of(
        name,
        detached,
        Some(&parsed),
        numstat.as_ref(),
        tracked,
    ))
}

/// Whether `cwd` is inside a Jujutsu repository: a real `.jj` directory in it or an ancestor, found without running a program, so a person who has enabled jj but works in a git repository pays no process for it. A `.jj` that is a symbolic link is not one, and a directory with a `.git` of its own ends the walk.
pub fn is_jj_repository(ports: &dyn Ports, cwd: &str) -> bool {
    let Some(mut directory) = ports.real_path(cwd) else {
        return false;
    };
    if ports.entry_kind(&directory) != Some(EntryKind::Directory) {
        return false;
    }
    for _ in 0..MAX_WALK_DEPTH {
        let join = |name: &str| {
            Path::new(&directory)
                .join(name)
                .to_string_lossy()
                .into_owned()
        };
        if ports.entry_kind(&join(".jj")) == Some(EntryKind::Directory) {
            return true;
        }
        if ports.entry_kind(&join(".git")).is_some() {
            return false;
        }
        let parent = Path::new(&directory).parent().map_or_else(
            || directory.clone(),
            |parent| parent.to_string_lossy().into_owned(),
        );
        if parent == directory {
            return false;
        }
        directory = parent;
    }
    false
}

/// The template one call reads the working-copy commit's change id, its local bookmarks, whether it differs from its parent and whether it conflicts with, as four unit-separated fields.
const JJ_TEMPLATE: &str = "change_id.shortest(8) ++ \"\\x1f\" ++ self.local_bookmarks().map(|bookmark| bookmark.name()).join(\"\\x1e\") ++ \"\\x1f\" ++ if(self.empty(), \"0\", \"1\") ++ \"\\x1f\" ++ if(self.conflict(), \"1\", \"0\")";

/// Read-only and prompt-safe: no pager, the working copy is not snapshotted, and the operation is read as it stands rather than reconciled, so a refresh never changes the repository.
const JJ_ARGS: [&str; 11] = [
    "--ignore-working-copy",
    "--at-operation=@",
    "--no-pager",
    "log",
    "-r",
    "@",
    "--no-graph",
    "--color",
    "never",
    "-T",
    JJ_TEMPLATE,
];

fn jj_label(text: &str) -> Option<String> {
    let clean = sanitise_display_text(text);
    let clean = clean.trim_matches(crate::sanitise::is_js_space);
    if clean.is_empty() {
        None
    } else {
        Some(clean.chars().take(MAX_LABEL_CODE_POINTS).collect())
    }
}

fn parse_jj(output: &str) -> Option<VcsStatus> {
    let line = output
        .strip_suffix("\r\n")
        .or_else(|| output.strip_suffix('\n'))
        .unwrap_or(output);
    if line.contains('\n') || line.contains('\r') {
        return None;
    }
    let fields: Vec<&str> = line.split(FIELD_SEPARATOR).collect();
    if fields.len() != FIELD_COUNT {
        return None;
    }
    let (change_id, bookmarks_text, dirty_flag, conflict_flag) =
        (fields[0], fields[1], fields[2], fields[3]);
    if !matches!(dirty_flag, "0" | "1") || !matches!(conflict_flag, "0" | "1") {
        return None;
    }
    let bookmarks: Vec<&str> = if bookmarks_text.is_empty() {
        Vec::new()
    } else {
        bookmarks_text.split(BOOKMARK_SEPARATOR).collect()
    };
    if bookmarks.contains(&"") {
        return None;
    }
    let branch = jj_label(bookmarks.first().copied().unwrap_or(change_id))?;
    Some(VcsStatus {
        kind: VcsKind::Jj,
        branch,
        detached: false,
        dirty: dirty_flag == "1",
        conflict: conflict_flag == "1",
        ahead: 0.0,
        behind: 0.0,
        line_diff: None,
        files: None,
    })
}

/// The status of the Jujutsu repository `cwd` is in, from one `jj log` call, or `None` when jj is missing, `cwd` is not in a repository, or the output is not the shape the template makes (an incompatible jj).
pub fn read_jj_status(ports: &dyn Ports, cwd: &str) -> Option<VcsStatus> {
    let directory = ports.real_path(cwd)?;
    parse_jj(&ports.run(JJ, &JJ_ARGS, &directory)?)
}
