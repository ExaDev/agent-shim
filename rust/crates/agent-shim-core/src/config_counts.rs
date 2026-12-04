//! What the session's configuration holds that shapes its context, as counts.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::path_join::join_path;
use crate::ports::{EntryKind, Ports};

/// What the session's configuration holds that shapes its context, as counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigCounts {
    /// CLAUDE.md and CLAUDE.local.md files, in the configuration directory and the project.
    pub claude_md: usize,
    /// Markdown files under a `rules` directory, at any depth, each file counted once.
    pub rules: usize,
    /// MCP servers configured for the user and for the project, a server named in both scopes counting in each.
    pub mcp_servers: usize,
    /// Hook events with at least an entry in a settings file: the keys of its `hooks` object, not the commands under them.
    pub hook_events: usize,
}

/// The most directories and the most entries a rules tree walk visits: a rules directory is a handful of files, so the bounds only matter when one points at a tree it should not.
const MAX_RULE_DIRECTORIES: usize = 1_000;
const MAX_RULE_ENTRIES: usize = 10_000;
/// The largest configuration file read, in bytes.
const MAX_CONFIG_FILE_BYTES: u64 = 8 * 1_048_576;

/// The parts of a settings or global configuration file the counts read; fields of another type read as absent.
struct ConfigFile {
    mcp_servers: Option<Map<String, Value>>,
    hooks: Option<Map<String, Value>>,
    disabled_mcp_servers: Option<Vec<String>>,
    disabled_mcpjson_servers: Option<Vec<String>>,
}

/// A list of names, with anything in it that is not a name left out, and a value that is not a list read as none.
fn name_list(value: Option<&Value>) -> Option<Vec<String>> {
    let value = value?;
    Some(value.as_array().map_or_else(Vec::new, |items| {
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    }))
}

fn read_config_file(ports: &dyn Ports, file: &str) -> Option<ConfigFile> {
    // A range of no bytes reports the file's size without reading any of it.
    let size = ports.read_range(file, 0, 0)?.size;
    if size > MAX_CONFIG_FILE_BYTES {
        return None;
    }
    let raw: Value = serde_json::from_str(&ports.read_text(file)?).ok()?;
    let map = raw.as_object()?;
    Some(ConfigFile {
        mcp_servers: map.get("mcpServers").and_then(Value::as_object).cloned(),
        hooks: map.get("hooks").and_then(Value::as_object).cloned(),
        disabled_mcp_servers: name_list(map.get("disabledMcpServers")),
        disabled_mcpjson_servers: name_list(map.get("disabledMcpjsonServers")),
    })
}

fn names_of(file: Option<&ConfigFile>) -> BTreeSet<String> {
    file.and_then(|file| file.mcp_servers.as_ref())
        .map_or_else(BTreeSet::new, |servers| servers.keys().cloned().collect())
}

fn hook_events_of(file: Option<&ConfigFile>) -> usize {
    file.and_then(|file| file.hooks.as_ref())
        .map_or(0, Map::len)
}

/// What a path names with its links followed: the ports' own `entry_kind` does not follow a final link, and the configuration directory of a session is often a farm of links.
fn followed_kind(ports: &dyn Ports, target: &str) -> Option<EntryKind> {
    ports.entry_kind(&ports.real_path(target)?)
}

/// Whether anything other than a directory is at `file` once its links are followed.
fn is_file(ports: &dyn Ports, file: &str) -> bool {
    followed_kind(ports, file).is_some_and(|kind| kind != EntryKind::Directory)
}

struct RuleWalk<'a> {
    ports: &'a dyn Ports,
    visited: BTreeSet<String>,
    entries: usize,
    directories: usize,
}

impl RuleWalk<'_> {
    /// The Markdown files under a rules directory, each file counted once however many links reach it, and no directory walked twice, which is what stops a link back up the tree from walking it for ever.
    fn walk(&mut self, directory: &str) -> usize {
        let Some(real) = self.ports.real_path(directory) else {
            return 0;
        };
        if self.visited.contains(&real) || self.directories >= MAX_RULE_DIRECTORIES {
            return 0;
        }
        self.visited.insert(real.clone());
        self.directories += 1;
        let Some(names) = self.ports.list_directory(&real) else {
            return 0;
        };
        let mut count = 0;
        for name in names {
            if self.entries >= MAX_RULE_ENTRIES {
                break;
            }
            self.entries += 1;
            let entry = join_path(&real, &name);
            match followed_kind(self.ports, &entry) {
                Some(EntryKind::Directory) => count += self.walk(&entry),
                Some(EntryKind::File) if name.ends_with(".md") => {
                    if let Some(target) = self.ports.real_path(&entry)
                        && self.visited.insert(target)
                    {
                        count += 1;
                    }
                }
                _ => {}
            }
        }
        count
    }
}

fn count_rules(ports: &dyn Ports, root: &str) -> usize {
    RuleWalk {
        ports,
        visited: BTreeSet::new(),
        entries: 0,
        directories: 0,
    }
    .walk(root)
}

/// Whether two paths are one place, links resolved; a path that does not exist is compared as written.
fn same_location(ports: &dyn Ports, left: &str, right: &str) -> bool {
    ports
        .real_path(left)
        .unwrap_or_else(|| ports.absolute_path(left))
        == ports
            .real_path(right)
            .unwrap_or_else(|| ports.absolute_path(right))
}

/// `Some` only for a pinned directory that is not empty.
fn pinned_directory(
    ports: &dyn Ports,
    env: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let _ = ports;
    env.get("CLAUDE_CONFIG_DIR")
        .filter(|pinned| !pinned.is_empty())
        .cloned()
}

/// Counts what the session's configuration holds, as Claude Code finds it: in the user's configuration directory, and in `project_directory` when one is given. A project's `.claude` directory that is the user's own (a session started in the configuration directory) is read once, as the user scope.
pub fn count_configuration(
    ports: &dyn Ports,
    env: &std::collections::BTreeMap<String, String>,
    project_directory: Option<&str>,
) -> ConfigCounts {
    let pinned = pinned_directory(ports, env);
    let home = ports.home_directory();
    let user_directory = pinned
        .clone()
        .unwrap_or_else(|| join_path(&home, ".claude"));
    let user_settings = read_config_file(ports, &join_path(&user_directory, "settings.json"));
    // The global configuration file sits inside a pinned directory, and beside the home directory's `.claude` otherwise.
    let global_file = if pinned.is_some() {
        join_path(&user_directory, ".claude.json")
    } else {
        join_path(&home, ".claude.json")
    };
    let global = read_config_file(ports, &global_file);
    let mut user_servers: BTreeSet<String> = names_of(user_settings.as_ref())
        .union(&names_of(global.as_ref()))
        .cloned()
        .collect();
    for name in global
        .as_ref()
        .and_then(|global| global.disabled_mcp_servers.as_ref())
        .into_iter()
        .flatten()
    {
        user_servers.remove(name);
    }
    let mut project_servers: BTreeSet<String> = BTreeSet::new();
    let mut claude_md = usize::from(is_file(ports, &join_path(&user_directory, "CLAUDE.md")));
    let mut rules = count_rules(ports, &join_path(&user_directory, "rules"));
    let mut hook_events = hook_events_of(user_settings.as_ref());
    if let Some(project) = project_directory {
        let project_claude = join_path(project, ".claude");
        let project_is_user = same_location(ports, &project_claude, &user_directory);
        let mut files = vec![
            join_path(project, "CLAUDE.md"),
            join_path(project, "CLAUDE.local.md"),
            join_path(&project_claude, "CLAUDE.local.md"),
        ];
        if !project_is_user {
            files.push(join_path(&project_claude, "CLAUDE.md"));
        }
        claude_md += files.iter().filter(|file| is_file(ports, file)).count();
        let mut mcp_json =
            names_of(read_config_file(ports, &join_path(project, ".mcp.json")).as_ref());
        if !project_is_user {
            rules += count_rules(ports, &join_path(&project_claude, "rules"));
            let settings = read_config_file(ports, &join_path(&project_claude, "settings.json"));
            let local = read_config_file(ports, &join_path(&project_claude, "settings.local.json"));
            hook_events += hook_events_of(settings.as_ref()) + hook_events_of(local.as_ref());
            project_servers.extend(names_of(settings.as_ref()));
            project_servers.extend(names_of(local.as_ref()));
            for name in local
                .as_ref()
                .and_then(|local| local.disabled_mcpjson_servers.as_ref())
                .into_iter()
                .flatten()
            {
                mcp_json.remove(name);
            }
        }
        project_servers.extend(mcp_json);
    }
    ConfigCounts {
        claude_md,
        rules,
        mcp_servers: user_servers.len() + project_servers.len(),
        hook_events,
    }
}
