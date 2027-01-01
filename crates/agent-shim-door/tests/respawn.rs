//! The replacement a stalled door starts for itself, and the start lock that keeps it the only one.
#![cfg(unix)]

use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::real_port::start_replacement_door;

struct Home(PathBuf, LayoutPaths);

impl Home {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "agent-shim-respawn-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let paths = LayoutPaths::build(&root.to_string_lossy());
        std::fs::create_dir_all(&paths.frontdoor_dir).unwrap();
        Self(root, paths)
    }

    fn lock(&self) -> &Path {
        Path::new(&self.1.frontdoor_lock_file)
    }

    fn lock_held_by(&self, pid: u32) {
        std::fs::write(self.lock(), format!("{{\"pid\":{pid},\"at\":0}}\n")).unwrap();
    }

    fn holder(&self) -> u64 {
        let text = std::fs::read_to_string(self.lock()).unwrap();
        let lock: serde_json::Value = serde_json::from_str(&text).unwrap();
        lock["pid"].as_u64().unwrap()
    }

    /// Starts the replacement of this process as `generation` and returns what it logged.
    fn replace(&self, generation: u32) -> String {
        let lines = RefCell::new(Vec::new());
        start_replacement_door(&self.1, std::process::id(), generation, &|line| {
            lines.borrow_mut().push(line.to_owned());
        });
        lines.into_inner().join("\n")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The pid of a process that has ended and been waited for.
fn ended_process() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    child.id()
}

fn started(log: &str) -> u64 {
    let rest = log
        .strip_prefix("started replacement door ")
        .unwrap_or_else(|| panic!("{log}"));
    rest.split(' ').next().unwrap().parse().unwrap()
}

#[test]
fn a_replacement_is_of_the_next_generation_and_holds_the_start_lock() {
    let home = Home::new();
    let log = home.replace(0);
    assert_eq!(home.holder(), started(&log));
    assert!(
        log.ends_with("of generation 1, which binds once this process is gone"),
        "{log}"
    );
}

#[test]
fn a_replacement_past_the_immediate_generations_names_the_cooldown_it_waits() {
    let home = Home::new();
    let log = home.replace(3);
    assert!(
        log.contains("of generation 4") && log.contains("ms cooldown has passed"),
        "{log}"
    );
}

#[test]
fn a_door_somebody_is_already_starting_is_not_raced() {
    let home = Home::new();
    home.lock_held_by(std::process::id());
    let log = home.replace(0);
    assert!(log.starts_with("not starting a replacement"), "{log}");
    assert_eq!(home.holder(), u64::from(std::process::id()));
}

#[test]
fn a_dead_starters_lock_is_cleared_for_the_replacement() {
    let home = Home::new();
    home.lock_held_by(ended_process());
    let log = home.replace(0);
    assert_eq!(home.holder(), started(&log));
}

#[test]
fn a_dead_starters_lock_that_cannot_be_cleared_is_named_and_nothing_started() {
    let home = Home::new();
    let dead = ended_process();
    home.lock_held_by(dead);
    let directory = Path::new(&home.1.frontdoor_dir);
    let allow = |mode| {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(directory, permissions).unwrap();
    };
    allow(0o500);
    let log = home.replace(0);
    allow(0o700);
    assert!(
        log.starts_with("could not start a replacement door"),
        "{log}"
    );
    assert!(log.contains("start lock"), "{log}");
    assert_eq!(home.holder(), u64::from(dead));
}
