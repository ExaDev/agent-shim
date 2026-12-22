//! Which processes are sessions running against an identity's directory, told by the configuration directory in each process's own environment: the launcher sets it for every session it starts, and a person who exports it by hand names the same directory. The process table is read by the caller; what is here decides what it shows. An environment is never returned or reported, only a process id and a program name.

use std::collections::BTreeSet;

use crate::identity_rename::SessionProcess;
use crate::path_join::resolve_absolute;

/// The assignment that names the directory a Claude Code process runs against.
const VARIABLE_PREFIX: &str = "CLAUDE_CONFIG_DIR=";

/// The root of the Linux process table.
const PROC_ROOT: &str = "/proc";

/// What reading one file of a process's `/proc` entry found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcRead {
    Text(String),
    /// The process has gone.
    Absent,
    /// This user may not read it.
    Unreadable,
}

/// The reads of the Linux process table.
pub trait ProcessTable {
    /// The names in a directory.
    ///
    /// # Errors
    ///
    /// Gives why it could not be listed, since an empty answer would read as "nothing is running".
    fn list(&self, directory: &str) -> Result<Vec<String>, String>;
    fn read(&self, file: &str) -> ProcRead;
}

/// One process as the process table lists it.
struct Listed {
    pid: u32,
    parent: u32,
    program: String,
}

/// The roots of the processes that carry the directory, without the asking process and the helper it started to ask: a session's hooks, shells and servers are not listed beside it.
fn roots_of(matches: Vec<Listed>, own_pid: u32) -> Vec<SessionProcess> {
    let pids: BTreeSet<u32> = matches.iter().map(|listed| listed.pid).collect();
    matches
        .into_iter()
        .filter(|listed| {
            listed.pid != own_pid && listed.parent != own_pid && !pids.contains(&listed.parent)
        })
        .map(|listed| SessionProcess {
            pid: listed.pid,
            program: listed.program,
        })
        .collect()
}

/// Where a path really is: its trailing slashes and dot segments removed, then its links followed.
fn canonical(directory: &str, realpath: &dyn Fn(&str) -> String) -> String {
    realpath(&resolve_absolute(directory))
}

/// Whether `rest` is `spelling` followed by the end of the word: a space, the end, or slashes and then either.
fn starts_with_word(rest: &str, spelling: &str) -> bool {
    rest.strip_prefix(spelling).is_some_and(|after| {
        let after = after.trim_start_matches('/');
        after.is_empty() || after.starts_with(' ')
    })
}

/// Whether `text`, a command line followed by its environment separated by spaces, assigns the wanted directory as a whole word, so `/work2` is not `/work`. A directory with a space in it is only recognised spelled as asked or as it really is.
fn carries_directory(text: &str, wanted: &str, realpath: &dyn Fn(&str) -> String) -> bool {
    let real = canonical(wanted, realpath);
    text.match_indices(VARIABLE_PREFIX)
        .filter(|(at, _)| *at == 0 || text[..*at].ends_with(' '))
        .any(|(at, _)| {
            let rest = &text[at + VARIABLE_PREFIX.len()..];
            let value = rest.split(' ').next().unwrap_or(rest);
            starts_with_word(rest, wanted)
                || starts_with_word(rest, &real)
                || (!value.is_empty() && canonical(value, realpath) == real)
        })
}

/// The sessions in the output of `ps -E -ww -o pid=,ppid=,command=` that run against `directory`. `ps` prints no environment for a process it may not read, and such a row looks like one with an empty environment, so it is not counted.
#[must_use]
pub fn sessions_in_listing(
    listing: &str,
    directory: &str,
    own_pid: u32,
    realpath: &dyn Fn(&str) -> String,
) -> Vec<SessionProcess> {
    let matches = listing
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let (parent, command) = rest.trim_start().split_once(char::is_whitespace)?;
            let command = command.trim_start();
            let listed = Listed {
                pid: pid.parse().ok()?,
                parent: parent.parse().ok()?,
                program: command
                    .split(' ')
                    .next()
                    .and_then(|executable| executable.rsplit('/').next())
                    .unwrap_or(command)
                    .to_owned(),
            };
            carries_directory(command, directory, realpath).then_some(listed)
        })
        .collect();
    roots_of(matches, own_pid)
}

/// The parent in `/proc/<pid>/stat`: the second field after the command name, which is in parentheses and may itself hold parentheses, so the fields are counted from the last closing one.
fn parent_of(stat: &str) -> Option<u32> {
    let after = stat.rfind(')').map_or(stat, |at| &stat[at + 1..]);
    after.split_whitespace().nth(1)?.parse().ok()
}

/// The sessions on Linux that run against `directory`, read from each process's own environment.
///
/// # Errors
///
/// When the process table cannot be listed, or a process of user `uid` withholds its environment: it might be a session, and saying nothing is running would be a guess.
pub fn sessions_in_proc(
    table: &dyn ProcessTable,
    directory: &str,
    own_pid: u32,
    uid: u32,
    realpath: &dyn Fn(&str) -> String,
) -> Result<Vec<SessionProcess>, String> {
    let real = canonical(directory, realpath);
    let text = |entry: &str, file: &str| match table.read(&format!("{PROC_ROOT}/{entry}/{file}")) {
        ProcRead::Text(text) => Some(text),
        ProcRead::Absent | ProcRead::Unreadable => None,
    };
    let program = |entry: &str| {
        text(entry, "comm")
            .map(|name| name.trim().to_owned())
            .unwrap_or_default()
    };
    let mut matches = Vec::new();
    for entry in table.list(PROC_ROOT)? {
        let Ok(pid) = entry.parse::<u32>() else {
            continue;
        };
        let environment = match table.read(&format!("{PROC_ROOT}/{entry}/environ")) {
            ProcRead::Text(environment) => environment,
            ProcRead::Absent => continue,
            ProcRead::Unreadable => {
                let owner = text(&entry, "status").and_then(|status| {
                    status
                        .lines()
                        .find_map(|line| line.strip_prefix("Uid:"))?
                        .split_whitespace()
                        .next()?
                        .parse::<u32>()
                        .ok()
                });
                if owner != Some(uid) {
                    continue;
                }
                let program = program(&entry);
                let shown = if program.is_empty() {
                    "unknown program"
                } else {
                    &program
                };
                return Err(format!(
                    "Cannot read the environment of pid {entry} ({shown}), a process of yours, so cannot tell whether it is a session running against {directory}. End it, then run the command again."
                ));
            }
        };
        let carries = environment
            .split('\0')
            .filter_map(|variable| variable.strip_prefix(VARIABLE_PREFIX))
            .any(|value| !value.is_empty() && canonical(value, realpath) == real);
        if !carries {
            continue;
        }
        if let Some(parent) = text(&entry, "stat").and_then(|stat| parent_of(&stat)) {
            matches.push(Listed {
                pid,
                parent,
                program: program(&entry),
            });
        }
    }
    Ok(roots_of(matches, own_pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const OWN: u32 = 99;
    const UID: u32 = 501;

    fn real(path: &str) -> String {
        path.replace("/link", "/state/work")
    }

    fn pids(found: &[SessionProcess]) -> Vec<u32> {
        found.iter().map(|session| session.pid).collect()
    }

    #[derive(Default)]
    struct Table(BTreeMap<String, ProcRead>);

    impl Table {
        fn process(mut self, pid: u32, parent: u32, environment: ProcRead, uid: u32) -> Self {
            let mut put = |file: &str, read| {
                self.0.insert(format!("/proc/{pid}/{file}"), read);
            };
            put("environ", environment);
            put("comm", ProcRead::Text("cla(u) de\n".to_owned()));
            put(
                "stat",
                ProcRead::Text(format!("{pid} (cla(u) de) S {parent} 1 1")),
            );
            put(
                "status",
                ProcRead::Text(format!("Name:\tx\nUid:\t{uid}\t0\t0\t0\n")),
            );
            self
        }
    }

    impl ProcessTable for Table {
        fn list(&self, _: &str) -> Result<Vec<String>, String> {
            let mut names: Vec<String> = self
                .0
                .keys()
                .filter_map(|path| path.split('/').nth(2).map(str::to_owned))
                .collect();
            names.dedup();
            names.push("self".to_owned());
            Ok(names)
        }

        fn read(&self, file: &str) -> ProcRead {
            self.0.get(file).cloned().unwrap_or(ProcRead::Absent)
        }
    }

    fn text(environment: &str) -> ProcRead {
        ProcRead::Text(environment.to_owned())
    }

    #[test]
    fn proc_gives_the_root_of_each_session_on_the_directory_however_it_is_spelled() {
        let table = Table::default()
            .process(10, 1, text("A=1\0CLAUDE_CONFIG_DIR=/state/work\0"), UID)
            .process(11, 10, text("CLAUDE_CONFIG_DIR=/state/work"), UID)
            .process(12, 1, text("CLAUDE_CONFIG_DIR=/state/work2"), UID)
            .process(13, 1, text("CLAUDE_CONFIG_DIR=/link/"), UID)
            .process(14, 1, text("XCLAUDE_CONFIG_DIR=/state/work"), UID)
            .process(15, OWN, text("CLAUDE_CONFIG_DIR=/state/work"), UID)
            .process(OWN, 1, text("CLAUDE_CONFIG_DIR=/state/work"), UID);
        let found = sessions_in_proc(&table, "/state/work", OWN, UID, &real).expect("reads");
        assert_eq!(pids(&found), [10, 13]);
        assert_eq!(found[0].program, "cla(u) de");
    }

    #[test]
    fn proc_refuses_to_guess_about_a_process_of_the_same_user_only() {
        let others = Table::default().process(10, 1, ProcRead::Unreadable, UID + 1);
        assert_eq!(
            sessions_in_proc(&others, "/state/work", OWN, UID, &real),
            Ok(Vec::new())
        );
        let own = others.process(20, 1, ProcRead::Unreadable, UID);
        let refused = sessions_in_proc(&own, "/state/work", OWN, UID, &real).expect_err("refuses");
        assert!(refused.contains("pid 20 (cla(u) de)"), "{refused}");
    }

    #[test]
    fn a_listing_is_matched_by_whole_words() {
        let listing = "   10     1 /usr/bin/claude --x A=1 CLAUDE_CONFIG_DIR=/state/work B=2\n\
             11 10 node CLAUDE_CONFIG_DIR=/state/work\n\
             12 1 claude CLAUDE_CONFIG_DIR=/state/work2\n\
             13 1 claude CLAUDE_CONFIG_DIR=/link/\n\
             14 1 claude XCLAUDE_CONFIG_DIR=/state/work\n\
             99 1 agent-shim CLAUDE_CONFIG_DIR=/state/work\n";
        let found = sessions_in_listing(listing, "/state/work", OWN, &real);
        assert_eq!(pids(&found), [10, 13]);
        assert_eq!(found[0].program, "claude");
    }

    #[test]
    fn a_listing_finds_a_directory_with_a_space_spelled_as_asked() {
        let found = sessions_in_listing(
            "10 1 claude CLAUDE_CONFIG_DIR=/state/my work B=2\n",
            "/state/my work",
            OWN,
            &real,
        );
        assert_eq!(pids(&found), [10]);
    }
}
