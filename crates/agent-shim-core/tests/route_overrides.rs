//! What `route-overrides.json` says, how one entry of it is set, removed and renamed, and how the reader the front door consults on each request behaves.

use std::cell::{Cell, RefCell};
use std::path::Path;

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError, FsEntryKind, MemoryConfigFs};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::route_overrides::{
    OverrideScopeIds, RouteOverrideScope, RouteOverridesCache, RouteOverridesRead, is_override_key,
    no_route_overrides, override_matches, read_route_overrides, route_overrides_renamed,
    with_route_override, write_route_overrides,
};
use serde_json::{Value, json};

const FILE: &str = "/state/route-overrides.json";

/// A file system of the one file: what it holds, its revision, and what was asked of it.
#[derive(Default)]
struct OneFile {
    text: RefCell<Option<String>>,
    revision: Cell<u32>,
    /// The code a read fails with.
    read_error: Option<i32>,
    /// Whether naming the revision fails too.
    stat_fails: bool,
    /// A write that lands while the next read is under way.
    write_during_read: Cell<bool>,
    reads: Cell<u32>,
}

impl OneFile {
    fn holding(text: &str) -> Self {
        Self {
            text: RefCell::new(Some(text.to_owned())),
            revision: Cell::new(1),
            ..Self::default()
        }
    }

    fn failure(&self) -> std::io::Error {
        std::io::Error::from_raw_os_error(self.read_error.unwrap_or(13))
    }
}

impl ConfigFs for OneFile {
    fn absolute(&self, path: &str) -> String {
        path.to_owned()
    }
    fn read_utf8(&self, _: &Path) -> std::io::Result<Option<String>> {
        self.reads.set(self.reads.get() + 1);
        if self.read_error.is_some() {
            return Err(self.failure());
        }
        if self.write_during_read.take() {
            self.revision.set(self.revision.get() + 1);
        }
        Ok(self.text.borrow().clone())
    }
    fn stat_kind(&self, _: &Path) -> std::io::Result<Option<FsEntryKind>> {
        if self.stat_fails {
            return Err(self.failure());
        }
        let there = self.text.borrow().is_some() || self.read_error.is_some();
        Ok(there.then_some(FsEntryKind::File))
    }
    fn lstat_kind(&self, path: &Path) -> std::io::Result<Option<FsEntryKind>> {
        self.stat_kind(path)
    }
    fn file_revision(&self, path: &Path) -> std::io::Result<Option<String>> {
        Ok(self
            .stat_kind(path)?
            .map(|_| format!("r{}", self.revision.get())))
    }
    fn write_utf8(&self, _: &Path, _: &str) -> std::io::Result<()> {
        unreachable!("the reader writes nothing")
    }
    fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
        unreachable!("the reader writes nothing")
    }
    fn rename(&self, _: &Path, _: &Path) -> std::io::Result<()> {
        unreachable!("the reader writes nothing")
    }
    fn remove_file(&self, _: &Path) -> std::io::Result<()> {
        unreachable!("the reader writes nothing")
    }
    fn remove_dir_all(&self, _: &Path) -> std::io::Result<()> {
        unreachable!("the reader writes nothing")
    }
    fn list_dir(&self, _: &Path) -> std::io::Result<Option<Vec<String>>> {
        unreachable!("the reader lists nothing")
    }
}

/// One reader over one file, with the lines it logged.
struct Reader<'a> {
    fs: &'a OneFile,
    cache: RouteOverridesCache,
    lines: Vec<String>,
}

impl<'a> Reader<'a> {
    fn over(fs: &'a OneFile) -> Self {
        Self {
            fs,
            cache: RouteOverridesCache::new(),
            lines: Vec::new(),
        }
    }

    fn read(&mut self) -> RouteOverridesRead {
        let lines = &mut self.lines;
        self.cache
            .read(self.fs, Path::new(FILE), &mut |line| {
                lines.push(line.to_owned());
            })
            .expect("no failure of the moment")
    }

    fn table(&mut self) -> Value {
        match self.read() {
            RouteOverridesRead::Table(table) => table,
            RouteOverridesRead::Fault(fault) => panic!("a fault: {fault}"),
        }
    }
}

fn fault_of(fs: &OneFile) -> (String, Vec<String>) {
    let mut reader = Reader::over(fs);
    let RouteOverridesRead::Fault(fault) = reader.read() else {
        panic!("the file was read as a table");
    };
    reader.read();
    (fault, reader.lines)
}

fn identity(name: &str) -> RouteOverrideScope {
    RouteOverrideScope::Identity(name.to_owned())
}

fn set(
    table: &Value,
    scope: &RouteOverrideScope,
    key: &str,
    target: Option<&str>,
) -> Result<Value, ConfigStoreError> {
    with_route_override(table, scope, key, target)
}

fn targets(table: &Value, ids: &OverrideScopeIds<'_>, model: &str) -> Vec<String> {
    override_matches(table, ids, model)
        .into_iter()
        .map(|found| found.target)
        .collect()
}

#[test]
fn nothing_is_read_while_the_file_does_not_exist() {
    let fs = OneFile::default();
    let mut reader = Reader::over(&fs);
    assert_eq!(reader.table(), no_route_overrides());
    assert_eq!(reader.table(), no_route_overrides());
    assert_eq!(fs.reads.get(), 0);
}

#[test]
fn the_file_is_read_once_for_each_revision_and_logged_about_only_when_it_is_at_fault() {
    let fs = OneFile::holding(r#"{"schemaVersion":1,"global":{"opus":"z/a"}}"#);
    let mut reader = Reader::over(&fs);
    for _ in 0..3 {
        assert_eq!(reader.table()["global"]["opus"], "z/a");
    }
    assert_eq!(fs.reads.get(), 1);
    fs.revision.set(2);
    *fs.text.borrow_mut() = Some(r#"{"schemaVersion":1}"#.to_owned());
    assert_eq!(reader.table(), no_route_overrides());
    assert_eq!(reader.table(), no_route_overrides());
    assert_eq!(fs.reads.get(), 2);
    assert!(reader.lines.is_empty(), "{:?}", reader.lines);
}

#[test]
fn a_read_that_raced_a_write_is_not_kept() {
    let fs = OneFile::holding(r#"{"schemaVersion":1}"#);
    fs.write_during_read.set(true);
    let mut reader = Reader::over(&fs);
    reader.table();
    reader.table();
    assert_eq!(fs.reads.get(), 2);
    reader.table();
    assert_eq!(fs.reads.get(), 2);
}

#[test]
fn a_file_that_cannot_be_used_is_a_fault_naming_no_path_logged_once() {
    for (text, fragment) in [
        ("{", "not JSON"),
        ("", "not JSON"),
        (r#"{"schemaVersion":1,"global":{"opus":5}}"#, "global.opus"),
        (r#"{"schemaVersion":1,"sessions":[]}"#, "sessions"),
        (r#"{"schemaVersion":2}"#, "schemaVersion"),
    ] {
        let (fault, lines) = fault_of(&OneFile::holding(text));
        assert!(fault.contains(fragment), "{text}: {fault}");
        assert_eq!(lines.len(), 1, "{text}");
        assert!(!lines[0].contains("/state/"), "{}", lines[0]);
    }
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_read_or_even_examined_is_a_fault_and_never_no_overrides() {
    for stat_fails in [false, true] {
        let (fault, lines) = fault_of(&OneFile {
            read_error: Some(13),
            stat_fails,
            ..OneFile::default()
        });
        assert_eq!(fault, "the route overrides file cannot be read (EACCES)");
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains("/state/"), "{}", lines[0]);
    }
}

#[test]
fn two_keys_of_one_table_that_differ_only_in_case_are_named_with_their_table() {
    for (text, table) in [
        (
            r#"{"schemaVersion":1,"global":{"opus":"z/a","OPUS":"z/b"}}"#,
            "global",
        ),
        (
            r#"{"schemaVersion":1,"providers":{"z":{"opus":"z/a","OPUS":"z/b"}}}"#,
            r#"providers "z""#,
        ),
        (
            r#"{"schemaVersion":1,"identities":{"work":{"Opus":"z/a","opus":"z/b"}}}"#,
            r#"identities "work""#,
        ),
        (
            r#"{"schemaVersion":1,"sessions":{"s1":{"Opus":"z/a","OPUS":"z/b"}}}"#,
            r#"sessions "s1""#,
        ),
    ] {
        assert_eq!(
            fault_of(&OneFile::holding(text)).0,
            format!(
                r#"the route overrides file cannot be used: the {table} table has two keys that differ only in case ("opus")"#
            )
        );
    }
}

#[test]
fn a_key_a_hand_edit_wrote_in_another_case_is_matched() {
    let fs = OneFile::holding(
        r#"{"schemaVersion":1,"global":{"OPUS":"z/a"},"identities":{"work":{"CLAUDE-HAIKU-5-5":"z/h"}}}"#,
    );
    let table = Reader::over(&fs).table();
    let work = OverrideScopeIds {
        identity: Some("work"),
        ..OverrideScopeIds::default()
    };
    assert_eq!(targets(&table, &work, "claude-opus-5-5"), ["z/a"]);
    assert_eq!(targets(&table, &work, "Claude-Haiku-5-5"), ["z/h"]);
}

#[test]
fn the_narrowest_scope_wins_and_within_one_the_exact_name_does() {
    let table = json!({
        "schemaVersion": 1,
        "global": { "opus": "g/class", "claude-opus-5-5": "g/exact" },
        "providers": { "z": { "opus": "p/class" } },
        "identities": { "me": { "claude-opus-5-5": "i/exact" } },
        "sessions": { "s": { "sonnet": "s/class" } },
    });
    let none = OverrideScopeIds::default();
    let on_z = OverrideScopeIds {
        provider: Some("z"),
        ..none.clone()
    };
    let me_on_z = OverrideScopeIds {
        identity: Some("me"),
        ..on_z.clone()
    };
    let in_s = OverrideScopeIds {
        session_id: Some("s"),
        ..me_on_z.clone()
    };
    for (model, ids, target) in [
        ("claude-opus-5-5", &none, Some("g/exact")),
        ("claude-opus-5-1", &none, Some("g/class")),
        ("opus", &none, Some("g/class")),
        ("claude-opus-5-5[1m]", &none, Some("g/exact")),
        ("claude-opus-5-5", &on_z, Some("p/class")),
        ("claude-opus-5-5", &me_on_z, Some("i/exact")),
        ("claude-sonnet-5-5", &in_s, Some("s/class")),
        ("claude-haiku-5-5", &in_s, None),
        ("z/claude-opus-5-5", &none, None),
        ("magnum-opus", &none, None),
    ] {
        assert_eq!(
            targets(&table, ids, model).first().map(String::as_str),
            target,
            "{model}"
        );
    }
    assert_eq!(
        targets(&table, &me_on_z, "claude-opus-5-5"),
        ["i/exact", "p/class", "g/exact", "g/class"]
    );
}

#[test]
fn an_entry_is_set_replaced_and_removed_leaving_no_empty_table_or_scope() {
    let me = identity("me");
    let global = RouteOverrideScope::Global;
    let first = set(&no_route_overrides(), &me, "opus", Some("z/a")).expect("set");
    assert_eq!(
        first,
        json!({ "schemaVersion": 1, "identities": { "me": { "opus": "z/a" } } })
    );
    let second = set(&first, &me, "opus", Some("z/b")).expect("replaced");
    assert_eq!(
        second,
        json!({ "schemaVersion": 1, "identities": { "me": { "opus": "z/b" } } })
    );
    assert_eq!(
        set(&second, &me, "opus", None).expect("removed"),
        no_route_overrides()
    );
    let pointed = json!({
        "$schema": "./schema/RouteOverrides.schema.json",
        "schemaVersion": 1,
        "global": { "opus": "z/a" },
    });
    assert_eq!(
        set(&pointed, &global, "opus", None).expect("removed"),
        json!({ "$schema": "./schema/RouteOverrides.schema.json", "schemaVersion": 1 })
    );
}

#[test]
fn a_key_is_stored_and_removed_by_its_lower_case_spelling() {
    let global = RouteOverrideScope::Global;
    for (key, stored) in [("OPUS", "opus"), ("Claude-Opus-5-5", "claude-opus-5-5")] {
        let table = set(&no_route_overrides(), &global, key, Some("z/a")).expect("set");
        assert_eq!(table["global"], json!({ stored: "z/a" }));
    }
    let edited = json!({ "schemaVersion": 1, "global": { "OPUS": "z/a", "haiku": "z/h" } });
    assert_eq!(
        set(&edited, &global, "opus", None).expect("removed"),
        json!({ "schemaVersion": 1, "global": { "haiku": "z/h" } })
    );
}

#[test]
fn an_entry_no_reader_would_take_is_refused_and_so_is_the_removal_of_one_that_is_not_set() {
    let global = RouteOverrideScope::Global;
    let refused = |scope: &RouteOverrideScope, key: &str, target: Option<&str>| {
        let error = set(&no_route_overrides(), scope, key, target).expect_err("refused");
        assert!(matches!(error, ConfigStoreError::Usage(_)), "{error}");
        error.to_string()
    };
    for key in ["z/opus", "opus[1m]", "glm-5", "", "auto"] {
        assert!(!is_override_key(key), "{key}");
        refused(&global, key, Some("z/a"));
    }
    assert!(refused(&global, "opus", Some("auto")).contains("<provider>/auto"));
    refused(&global, "opus", Some(""));
    refused(
        &RouteOverrideScope::Session(String::new()),
        "opus",
        Some("z/a"),
    );
    assert_eq!(
        refused(&global, "opus", None),
        r#"No override of "opus" is set globally."#
    );
    assert_eq!(
        refused(&identity("work"), "opus", None),
        r#"No override of "opus" is set for identity "work"."#
    );
}

fn naming_work_and_z() -> Value {
    json!({
        "schemaVersion": 1,
        "global": {
            "opus": "acct:work/opus",
            "sonnet": "auto/work/sonnet",
            "haiku": "auto/identity:work",
            "fable": "auto/provider:work/x",
            "claude-opus-5-5": "z/glm",
            "claude-opus-5-1": "z",
            "claude-haiku-5-5": "auto/pool:z",
        },
        "identities": { "work": { "opus": "z/a" }, "client": { "haiku": "z/b" } },
        "providers": { "z": { "opus": "acct:work/opus" } },
    })
}

#[test]
fn a_renamed_identity_takes_its_scope_and_every_target_naming_it() {
    let table = set(
        &naming_work_and_z(),
        &identity("client"),
        "opus",
        Some("z/old"),
    )
    .expect("the new name's own entry");
    let (value, changes) =
        route_overrides_renamed(&table, "identity", "work", "client").expect("renamed");
    let mut global = table["global"].clone();
    global["opus"] = json!("acct:client/opus");
    global["sonnet"] = json!("auto/client/sonnet");
    global["haiku"] = json!("auto/identity:client");
    assert_eq!(value["global"], global);
    assert_eq!(
        value["identities"],
        json!({ "client": { "haiku": "z/b", "opus": "z/a" } })
    );
    assert_eq!(
        value["providers"],
        json!({ "z": { "opus": "acct:client/opus" } })
    );
    assert_eq!(
        changes,
        ["global", "providers z", "identities work -> client"]
    );

    let (bare, _) = route_overrides_renamed(
        &json!({ "schemaVersion": 1, "identities": { "work": { "opus": "z/a" } } }),
        "identity",
        "work",
        "client",
    )
    .expect("renamed");
    assert_eq!(
        bare,
        json!({ "schemaVersion": 1, "identities": { "client": { "opus": "z/a" } } })
    );
}

#[test]
fn a_renamed_provider_takes_its_scope_and_leaves_what_names_another_kind() {
    let table = naming_work_and_z();
    let (value, _) = route_overrides_renamed(&table, "provider", "z", "y").expect("renamed");
    let mut global = table["global"].clone();
    global["claude-opus-5-5"] = json!("y/glm");
    global["claude-opus-5-1"] = json!("y");
    assert_eq!(value["global"], global);
    assert_eq!(
        value["identities"],
        json!({ "work": { "opus": "y/a" }, "client": { "haiku": "y/b" } })
    );
    assert_eq!(
        value["providers"],
        json!({ "y": { "opus": "acct:work/opus" } })
    );
    assert!(route_overrides_renamed(&table, "identity", "nobody", "else").is_none());
}

#[test]
fn a_write_the_readers_would_refuse_leaves_the_file_as_it_was() {
    let fs = MemoryConfigFs::new();
    let paths = LayoutPaths::build("/state");
    let good = json!({ "schemaVersion": 1, "global": { "opus": "z/a" } });
    write_route_overrides(&fs, &paths, &good, 1, "t1").expect("written");
    let bad = json!({ "schemaVersion": 1, "sessions": { "": { "opus": "z/a" } } });
    assert!(matches!(
        write_route_overrides(&fs, &paths, &bad, 1, "t2"),
        Err(ConfigStoreError::Usage(_))
    ));
    assert_eq!(read_route_overrides(&fs, &paths).expect("read"), good);
}
