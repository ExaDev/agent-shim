//! The diagnostic capture's file: what it may be read by, and what a failed write costs.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a test fails by panicking"
)]

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use agent_shim_door::capture::create_file_capture;

#[test]
fn a_record_that_cannot_be_written_is_dropped_and_the_next_one_is_written() {
    let dir = std::env::temp_dir().join(format!("as-capture-{}", std::process::id()));
    let file = dir.join("logs").join("capture.jsonl");
    let capture = create_file_capture(file.clone(), Some(Arc::new(|| "now".to_owned())));
    std::fs::create_dir(&file).unwrap();
    capture.connect("dropped.example", 443, true);
    std::fs::remove_dir(&file).unwrap();
    capture.refused_tunnel("kept.example", 443);

    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "{\"ts\":\"now\",\"kind\":\"connect-refused\",\"host\":\"kept.example\",\"port\":443}\n"
    );
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    std::fs::remove_dir_all(&dir).unwrap();
}
