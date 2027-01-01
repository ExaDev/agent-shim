//! The live routing setting as the door keeps it between requests.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking"
)]

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_door::headroom_routing::RoutingSettingReader;
use agent_shim_door::state::{DoorFs, FileFingerprint};
use serde_json::{Value, json};

/// The errno a process with too many files open gets, which says nothing of the file.
const EMFILE: i32 = 24;

/// One file in memory, whose stat and read can each be made to fail for the moment.
#[derive(Default)]
struct Setting {
    text: Mutex<Option<(String, i64)>>,
    stat_fails: Mutex<bool>,
    read_fails: Mutex<bool>,
    reads: AtomicUsize,
}

impl Setting {
    fn put(&self, text: &str) {
        let mut held = self.text.lock().unwrap();
        let written = held.as_ref().map_or(1, |(_, at)| at + 1);
        *held = Some((text.to_owned(), written));
    }
}

fn unless(fails: &Mutex<bool>) -> io::Result<()> {
    if *fails.lock().unwrap() {
        Err(io::Error::from_raw_os_error(EMFILE))
    } else {
        Ok(())
    }
}

impl DoorFs for Setting {
    fn read_file_utf8(&self, _: &Path) -> io::Result<Option<String>> {
        unless(&self.read_fails)?;
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .text
            .lock()
            .unwrap()
            .as_ref()
            .map(|(text, _)| text.clone()))
    }
    fn lstat_fingerprint(&self, _: &Path) -> io::Result<Option<FileFingerprint>> {
        unless(&self.stat_fails)?;
        let held = self.text.lock().unwrap();
        Ok(held.as_ref().map(|(_, at)| FileFingerprint {
            mtime_ms: *at,
            size_bytes: 1,
        }))
    }
    fn write_file_private(&self, _: &Path, _: &str) -> io::Result<()> {
        unreachable!("a reader writes nothing")
    }
    fn write_file_exclusive(&self, _: &Path, _: &str) -> io::Result<bool> {
        unreachable!("a reader writes nothing")
    }
    fn mkdirp(&self, _: &Path) -> io::Result<()> {
        unreachable!("a reader writes nothing")
    }
    fn mkdir_private(&self, _: &Path) -> io::Result<()> {
        unreachable!("a reader writes nothing")
    }
    fn remove_recursive(&self, _: &Path) -> io::Result<()> {
        unreachable!("a reader writes nothing")
    }
    fn readdir(&self, _: &Path) -> io::Result<Vec<String>> {
        unreachable!("the setting is one file")
    }
    fn is_dir(&self, _: &Path) -> bool {
        unreachable!("the setting is one file")
    }
}

#[test]
fn the_setting_is_read_when_it_changes_and_kept_through_a_moments_fault() {
    let file = Arc::new(Setting::default());
    let reader =
        RoutingSettingReader::new(Arc::clone(&file) as Arc<dyn DoorFs>, "/routing.json".into());
    let read = || reader.read().unwrap().to_json();
    let none = json!({ "schemaVersion": 1, "sessions": {} });
    let global = |via: bool| -> Value {
        json!({ "schemaVersion": 1, "global": { "viaHeadroom": via }, "sessions": {} })
    };
    assert_eq!(read(), none);

    file.put(&global(true).to_string());
    assert_eq!(read(), global(true));
    assert_eq!(read(), global(true));
    assert_eq!(file.reads.load(Ordering::SeqCst), 1);

    for fails in [&file.stat_fails, &file.read_fails] {
        file.put(&global(false).to_string());
        *fails.lock().unwrap() = true;
        assert_eq!(read(), global(true), "the setting last read stands");
        *fails.lock().unwrap() = false;
        assert_eq!(read(), global(false), "the file is read once it can be");
        file.put(&global(true).to_string());
        assert_eq!(read(), global(true));
    }

    file.put("{ not json");
    assert!(reader.read().is_err());
    *file.text.lock().unwrap() = None;
    assert_eq!(read(), none);
}
