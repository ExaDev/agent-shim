//! The door's window and job keepers over a real state root, with a script in place of this executable.
#![cfg(unix)]
#![allow(clippy::tests_outside_test_module)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::keepers::{run_jobs, run_window_keeper};
use agent_shim_door::scheduled_work::ScheduledWork;
use agent_shim_door::state::RealDoorFs;
use serde_json::{Value, json};

const DAY_MS: f64 = 86_400_000.0;
const START_MS: f64 = 1_700_000_000_000.0;

struct World {
    root: PathBuf,
    now: Arc<Mutex<f64>>,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl World {
    /// A state root with one identity stored under another id than its name, whose anchors and job fall at midnight.
    fn new(name: &str, script: &str) -> Self {
        let root = std::env::temp_dir().join(format!("scheduled-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let world = Self {
            root,
            now: Arc::new(Mutex::new(START_MS)),
            lines: Arc::default(),
        };
        let midnight = json!([{ "days": ["mon", "tue", "wed", "thu", "fri", "sat", "sun"], "time": "00:00", "timeZone": "UTC" }]);
        world.write(
            "state/identities/stored-id/identity.json",
            &json!({ "name": "work", "anchors": midnight }),
        );
        world.write(
            "state/config.json",
            &json!({ "jobs": { "nightly": {
                "target": { "identity": "work" },
                "trigger": { "at": midnight },
                "prompt": "tidy",
                "cwd": "/",
                "timeout": "1h",
            } } }),
        );
        let paths = world.paths();
        let snapshot = Path::new(&paths.usage_snapshots_dir).join("stored-id.json");
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        let usage = json!({
            "schemaVersion": 1,
            "identity": "stored-id",
            "updatedAt": "2023-11-14T22:13:20.000Z",
            "providers": { "anthropic": { "rateLimit": {
                "observedAt": "2023-11-14T22:13:20.000Z",
                "headers": {},
                "unified": { "fiveHour": { "utilization": 0 } },
            } } },
        });
        std::fs::write(snapshot, usage.to_string()).unwrap();
        let program = world.program();
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        world
    }

    fn write(&self, relative: &str, contents: &Value) {
        let path = self.root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents.to_string()).unwrap();
    }

    fn paths(&self) -> LayoutPaths {
        LayoutPaths::build(&self.root.join("state").to_string_lossy())
    }

    fn program(&self) -> PathBuf {
        self.root.join("program")
    }

    fn ran(&self) -> String {
        std::fs::read_to_string(self.root.join("state/ran")).unwrap_or_default()
    }

    fn work(&self) -> ScheduledWork {
        let now = Arc::clone(&self.now);
        let lines = Arc::clone(&self.lines);
        ScheduledWork {
            fs: Arc::new(RealDoorFs),
            paths: self.paths(),
            program: self.program(),
            now_ms: Arc::new(move || *now.lock().unwrap()),
            log: Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
        }
    }

    fn pass_a_day(&self) {
        *self.now.lock().unwrap() += DAY_MS;
    }
}

const NOTES_ITS_ARGUMENTS: &str = r#"echo "$*" >> "$AGENT_SHIM_HOME/ran""#;

#[tokio::test]
async fn a_fallen_anchor_opens_the_window_of_the_identity_by_name() {
    let world = World::new("window", NOTES_ITS_ARGUMENTS);
    let ports = world.work().window_keeper();
    run_window_keeper(&ports).await.expect("the first run arms");
    assert_eq!(world.ran(), "");
    world.pass_a_day();
    run_window_keeper(&ports)
        .await
        .expect("the second run opens");
    assert_eq!(world.ran(), "__open-window work\n", "{:?}", world.lines);
}

#[tokio::test]
async fn a_due_job_runs_as_its_identity_and_says_why_it_failed() {
    let script = format!("{NOTES_ITS_ARGUMENTS}; echo 'no such folder' >&2; exit 1");
    let world = World::new("job", &script);
    let ports = world.work().job_keeper();
    run_jobs(&ports)
        .expect("the first run arms")
        .settled()
        .await;
    world.pass_a_day();
    run_jobs(&ports)
        .expect("the second run starts")
        .settled()
        .await;
    assert_eq!(world.ran(), "__run-job nightly work\n");
    let lines = world.lines.lock().unwrap();
    assert_eq!(
        lines.last().unwrap(),
        "job nightly: failed as work: no such folder"
    );
}

#[tokio::test]
async fn a_job_of_a_pool_runs_as_the_member_its_ranking_picks_by_name() {
    let world = World::new("pool", NOTES_ITS_ARGUMENTS);
    let config = std::fs::read_to_string(world.paths().global_config_file).unwrap();
    let mut config: Value = serde_json::from_str(&config).unwrap();
    config["jobs"]["nightly"]["target"] = json!({ "pool": "subs" });
    config["pools"] = json!({ "subs": { "identities": ["work"] } });
    world.write("state/config.json", &config);
    let ports = world.work().job_keeper();
    run_jobs(&ports).expect("arms").settled().await;
    world.pass_a_day();
    run_jobs(&ports).expect("starts").settled().await;
    assert_eq!(world.ran(), "__run-job nightly work\n", "{:?}", world.lines);
}

#[tokio::test]
async fn what_was_handled_is_kept_while_the_configuration_cannot_be_read() {
    let world = World::new("damaged", NOTES_ITS_ARGUMENTS);
    let (windows, jobs) = (world.work().window_keeper(), world.work().job_keeper());
    run_window_keeper(&windows).await.expect("arms");
    run_jobs(&jobs).expect("arms").settled().await;
    let paths = world.paths();
    let stamps = || {
        [&paths.usage_anchors_file, &paths.usage_jobs_file]
            .map(|file| std::fs::read_to_string(file).expect("stamps"))
    };
    let armed = stamps();

    std::fs::write(&paths.global_config_file, "{").unwrap();
    // A directory where the name of the active identity is kept fails the listing.
    std::fs::create_dir(&paths.active_identity_file).unwrap();
    assert!(run_jobs(&jobs).is_err());
    let listed = run_window_keeper(&windows).await;
    assert_eq!((listed.is_err(), stamps()), (true, armed));
}
