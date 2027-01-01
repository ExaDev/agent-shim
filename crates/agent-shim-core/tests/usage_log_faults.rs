//! A usage log that cannot be read is a fault, never a log with nothing in it: who was billed, which ids are taken and how fast a quota burns are all read from it.

use std::path::Path;

use agent_shim_core::config_store::{ConfigFs, MemoryConfigFs};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::usage::pool_pick::load_pool_members;
use agent_shim_core::usage::store::{read_recent_usage_records, read_usage_log};

const SEGMENT: &str = "2026-10-17.42.jsonl";

fn world() -> (MemoryConfigFs, LayoutPaths) {
    let fs = MemoryConfigFs::new();
    let paths = LayoutPaths::build("/state");
    let log = Path::new(&paths.usage_log_dir);
    fs.create_dir_all(log).unwrap();
    fs.write_utf8(&log.join(SEGMENT), "").unwrap();
    (fs, paths)
}

#[test]
fn a_segment_that_cannot_be_read_is_a_fault_to_every_reader() {
    let (fs, paths) = world();
    let log = Path::new(&paths.usage_log_dir);
    assert!(read_usage_log(&fs, log, None).unwrap().records.is_empty());

    fs.inject_read_fault(log.join(SEGMENT), "EMFILE");

    assert_eq!(
        read_usage_log(&fs, log, None).unwrap_err().io_code(),
        Some("EMFILE")
    );
    assert!(read_recent_usage_records(&fs, log, 5).is_err());
    // A day before the time asked about is never opened.
    let later = 1_893_456_000_000.0;
    assert!(read_usage_log(&fs, log, Some(later)).is_ok());

    let now = 1_792_195_200_000.0;
    let members = load_pool_members(&fs, &paths, &[], now, &|_| Ok(None), None);
    assert!(members.is_err());
}

#[test]
fn a_log_that_was_never_written_holds_nothing() {
    let (fs, _) = world();
    let none = Path::new("/state/none");
    assert!(read_usage_log(&fs, none, None).unwrap().records.is_empty());
    assert!(read_recent_usage_records(&fs, none, 5).unwrap().is_empty());
}
