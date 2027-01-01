//! What an identity whose record cannot be read is taken for: a fault of its own file leaves it without a name, and a fault of the moment is passed on, never read as an identity that is not there.

use std::io;
use std::path::{Path, PathBuf};

use agent_shim_core::config_store::{ConfigFs, ConfigStoreError, FsEntryKind, MemoryConfigFs};
use agent_shim_core::identity_rename::{
    NameRenameRecord, RENAME_JOURNAL_VERSION, read_name_rename_records,
    remove_settled_name_renames, write_name_rename_record,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::{identity_id_of, require_identity_id};

/// A store in which reading or listing `at` fails with `code`.
struct Faulty {
    store: MemoryConfigFs,
    at: PathBuf,
    code: &'static str,
}

impl Faulty {
    fn unless_at(&self, path: &Path) -> io::Result<()> {
        if path == self.at {
            return Err(io::Error::other(format!("[{}] failed", self.code)));
        }
        Ok(())
    }
}

impl ConfigFs for Faulty {
    fn absolute(&self, path: &str) -> String {
        self.store.absolute(path)
    }
    fn read_utf8(&self, path: &Path) -> io::Result<Option<String>> {
        self.unless_at(path)?;
        self.store.read_utf8(path)
    }
    fn write_utf8(&self, path: &Path, text: &str) -> io::Result<()> {
        self.store.write_utf8(path, text)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.store.create_dir_all(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.store.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.store.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.store.remove_dir_all(path)
    }
    fn list_dir(&self, path: &Path) -> io::Result<Option<Vec<String>>> {
        self.unless_at(path)?;
        self.store.list_dir(path)
    }
    fn lstat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        self.store.lstat_kind(path)
    }
    fn stat_kind(&self, path: &Path) -> io::Result<Option<FsEntryKind>> {
        self.store.stat_kind(path)
    }
}

/// A store of the identity `work`, filed under `w1`, in which reading `at` of the identities directory fails.
fn store(at: &str, code: &'static str) -> (Faulty, LayoutPaths) {
    let paths = LayoutPaths::build("/state");
    let identities = Path::new(&paths.identities_dir);
    let store = MemoryConfigFs::default();
    let file = identities.join("w1/identity.json");
    store
        .write_utf8(&file, r#"{"name":"work"}"#)
        .expect("an identity");
    let at = match at {
        "" => identities.to_path_buf(),
        at => identities.join(at),
    };
    (Faulty { store, at, code }, paths)
}

#[test]
fn a_fault_of_an_identitys_own_file_leaves_it_without_a_name() {
    for code in [
        "EPERM",
        "ENAMETOOLONG",
        "EACCES",
        "ELOOP",
        "EISDIR",
        "ENOTDIR",
    ] {
        let (fs, paths) = store("w1/identity.json", code);
        let id = identity_id_of(&fs, &paths, "work");
        assert_eq!(id.expect("the store was read"), None, "{code}");
    }
}

#[test]
fn a_fault_of_the_moment_is_passed_on_and_never_read_as_no_such_identity() {
    for (at, code) in [
        ("w1/identity.json", "EMFILE"),
        ("w1/identity.json", "EIO"),
        ("", "EMFILE"),
        ("", "EACCES"),
    ] {
        let (fs, paths) = store(at, code);
        for read in [
            identity_id_of(&fs, &paths, "work").map(|_| ()),
            require_identity_id(&fs, &paths, "work").map(|_| ()),
        ] {
            assert!(
                matches!(&read, Err(ConfigStoreError::Io { code: Some(named), .. }) if named == code),
                "{at} {code}: {read:?}"
            );
        }
    }
}

#[test]
fn an_interrupted_rename_is_remembered_while_the_identities_cannot_be_read() {
    let (fs, paths) = store("", "EMFILE");
    let record = NameRenameRecord {
        version: RENAME_JOURNAL_VERSION,
        id: "w1".to_owned(),
        from: "work".to_owned(),
        to: "office".to_owned(),
        started_at: "2026-10-08T10:00:00.000Z".to_owned(),
    };
    write_name_rename_record(&fs, &paths, &record).expect("a record");
    remove_settled_name_renames(&fs, &paths).expect_err("the identities cannot be read");
    assert_eq!(read_name_rename_records(&fs, &paths).len(), 1);
}
