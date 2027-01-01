//! What the door has seen of each target, which its ranked and adaptive modes choose by.

use std::path::PathBuf;
use std::sync::Arc;

use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::usage::windows::{RequestOutcome, UsageRecord};
use agent_shim_door::runtime::TargetObservationStore;
use agent_shim_door::state::{DoorFs, RealDoorFs};
use serde_json::json;

struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn line(at: &str, identity: &str, latency: u64) -> String {
    json!({
        "schemaVersion": 1, "at": at, "identity": identity, "provider": "z", "model": "glm-5.3",
        "route": "r", "method": "POST", "endpoint": "/v1/messages", "status": 200,
        "latencyMs": latency, "durationMs": latency, "outcome": "completed",
    })
    .to_string()
}

#[test]
fn a_restarted_door_ranks_a_target_by_its_history_and_what_finishes_after() {
    let root =
        Root(std::env::temp_dir().join(format!("agent-shim-targets-{}", std::process::id())));
    let paths = LayoutPaths::build(&root.0.to_string_lossy());
    std::fs::create_dir_all(&paths.usage_log_dir).unwrap();
    let lines = [
        line("2026-10-17T00:00:00.000Z", "one", 120),
        line("2026-10-17T00:01:00.000Z", "two", 240),
    ];
    std::fs::write(
        PathBuf::from(&paths.usage_log_dir).join("2026-10-17.4242.jsonl"),
        format!("{}\n", lines.join("\n")),
    )
    .unwrap();
    let fs: Arc<dyn DoorFs> = Arc::new(RealDoorFs);

    let store = TargetObservationStore::seed(&fs, &paths, &|line| panic!("{line}"));

    let seen = store.observation("z/glm-5.3").expect("the target was seen");
    assert_eq!(
        (seen.latency_ms, seen.success_rate),
        (Some(180.0), Some(1.0))
    );
    assert_eq!(store.observation("z/other"), None);
    assert_eq!(store.observation("one"), None);

    let mut aborted: UsageRecord = agent_shim_core::usage::store::read_recent_usage_records(
        &agent_shim_door::provider_route::DoorConfigFs(Arc::clone(&fs)),
        PathBuf::from(&paths.usage_log_dir).as_path(),
        1,
    )
    .unwrap()
    .remove(0);
    aborted.outcome = RequestOutcome::Aborted;
    store.observe(&aborted);
    store.observe(&aborted);

    let seen = store.observation("z/glm-5.3").expect("the target was seen");
    assert_eq!(
        (seen.latency_ms, seen.success_rate),
        (Some(180.0), Some(0.5))
    );
}
