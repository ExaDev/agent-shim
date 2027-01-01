//! The door's own events: what each says, and whom it names.
#![allow(clippy::tests_outside_test_module)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_shim_core::iso_time::iso_of;
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::identities::IdentityNameReader;
use agent_shim_core::usage::windows::UsageSnapshot;
use agent_shim_core::usage::{FIVE_HOUR_WINDOW_MS, SEVEN_DAY_WINDOW_MS};
use agent_shim_door::events::{
    DoorEventHub, LaunchEventPublisher, QUOTA_EXPIRING_EVENT_SOURCE, QuotaExpiringPublisher,
    USAGE_EVENT_SOURCE, usage_change_event_of,
};
use agent_shim_door::provider_route::DoorConfigFs;
use agent_shim_door::state::{FrontDoorSessionSummary, RealDoorFs};
use serde_json::{Value, json};

const NOW: u64 = 1_791_374_400_000;

#[allow(clippy::cast_precision_loss)]
fn clock(at: &Arc<AtomicU64>) -> Arc<dyn Fn() -> f64 + Send + Sync> {
    let at = Arc::clone(at);
    Arc::new(move || at.load(Ordering::SeqCst) as f64)
}

/// Everything the hub publishes under `source` from now on.
fn heard(hub: &DoorEventHub, source: &str) -> Arc<Mutex<Vec<Value>>> {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&heard);
    let listening = hub.subscribe(Some(&[source.to_owned()]), move |event| {
        kept.lock().unwrap().push(event.payload.clone());
    });
    std::mem::forget(listening);
    heard
}

/// A snapshot of `identity` whose named windows are used to a fraction and end at an instant.
#[allow(clippy::cast_precision_loss)]
fn snapshot(identity: &str, windows: &[(&str, f64, u64)]) -> UsageSnapshot {
    let at = iso_of(NOW as f64).unwrap();
    let windows: BTreeMap<_, _> = windows
        .iter()
        .map(|(window, used, resets)| {
            let resets = iso_of(*resets as f64).unwrap();
            (*window, json!({ "utilization": used, "resetsAt": resets }))
        })
        .collect();
    let limits = json!({ "observedAt": at, "headers": {}, "unified": windows });
    UsageSnapshot::from_json(&json!({
        "schemaVersion": 1,
        "identity": identity,
        "updatedAt": at,
        "providers": { "anthropic": { "lastRequestAt": at, "lastStatus": 200, "rateLimit": limits } },
    }))
    .unwrap()
}

#[test]
fn an_unspent_window_is_announced_once_in_its_final_span_and_its_successor_again() {
    let hub = DoorEventHub::new();
    let announced = heard(&hub, QUOTA_EXPIRING_EVENT_SOURCE);
    let now = Arc::new(AtomicU64::new(NOW));
    let last = |span: u64| NOW + span / 30 - 1_000;
    let (five_hours, week) = (last(FIVE_HOUR_WINDOW_MS), last(SEVEN_DAY_WINDOW_MS));
    let seed = [
        snapshot(
            "renamed",
            &[("fiveHour", 0.5, five_hours), ("sevenDay", 0.25, week)],
        ),
        snapshot("spent", &[("fiveHour", 1.0, five_hours)]),
        snapshot("reset", &[("fiveHour", 0.5, NOW)]),
        snapshot(
            "early",
            &[("fiveHour", 0.5, NOW + FIVE_HOUR_WINDOW_MS / 30)],
        ),
    ];
    let name_of = |id: &str| (id == "renamed").then(|| "client".to_owned());
    let publisher = QuotaExpiringPublisher::new(&hub, &seed, clock(&now), Arc::new(name_of));
    publisher.check();
    publisher.check();
    let taken = std::mem::take(&mut *announced.lock().unwrap());
    let told: Vec<_> = taken
        .iter()
        .map(|event| {
            (
                event["id"].as_str(),
                event["name"].as_str(),
                event["window"].as_str(),
            )
        })
        .collect();
    let to = (Some("renamed"), Some("client"));
    assert_eq!(
        told,
        [
            (to.0, to.1, Some("fiveHour")),
            (to.0, to.1, Some("sevenDay"))
        ]
    );

    let next = five_hours + FIVE_HOUR_WINDOW_MS;
    now.store(next - 1_000, Ordering::SeqCst);
    let unnamed = snapshot("gone", &[("fiveHour", 0.1, next)]);
    for usage in [&snapshot("renamed", &[("fiveHour", 0.1, next)]), &unnamed] {
        hub.publisher(USAGE_EVENT_SOURCE)
            .publish(usage_change_event_of(usage, None));
    }
    publisher.check();
    let taken = announced.lock().unwrap();
    let ids: Vec<_> = taken
        .iter()
        .map(|event| event["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["gone", "renamed"]);
    assert!(taken[0].get("name").is_none(), "{}", taken[0]);
    assert_eq!(taken[1]["utilization"], 0.1);
}

#[test]
fn a_launchs_events_carry_when_it_started_and_when_it_was_seen() {
    let hub = DoorEventHub::new();
    let seen = heard(&hub, "launch");
    let now = Arc::new(AtomicU64::new(1_000));
    let publisher = LaunchEventPublisher::new(&hub, clock(&now));
    let launch = |pid, started_at| FrontDoorSessionSummary {
        pid,
        started_at,
        supervisor_pid: None,
    };
    publisher.observe(&[launch(1, 10)], &[]);
    now.store(2_000, Ordering::SeqCst);
    // One that had died before it was ever seen is pruned and never registered.
    publisher.observe(&[launch(1, 10), launch(2, 20), launch(3, 30)], &[3]);
    now.store(3_000, Ordering::SeqCst);
    publisher.observe(&[launch(2, 20)], &[]);
    let told: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|event| {
            let at = |field: &str| event[field].as_f64().unwrap();
            (
                event["kind"].as_str().unwrap().to_owned(),
                at("pid"),
                at("startedAt"),
                at("observedAt"),
            )
        })
        .collect();
    let event = |kind: &str, pid, started, observed| (kind.to_owned(), pid, started, observed);
    assert_eq!(
        told,
        [
            event("pruned", 3.0, 30.0, 2_000.0),
            event("registered", 2.0, 20.0, 2_000.0),
            event("ended", 1.0, 10.0, 3_000.0),
        ]
    );
}

/// Writes the record an interrupted resync of the identity `id` left in its superseded farm.
fn displace(identities: &Path, id: &str, name: &str) {
    let farm = format!(".{id}.previous.4242.0f8fad5b-d9cb-469f-a165-70867728950e");
    write_record(&identities.join(farm), name);
}

fn write_record(farm: &Path, name: &str) {
    std::fs::create_dir_all(farm).unwrap();
    let record = json!({ "name": name, "allowAmbientCredential": false });
    std::fs::write(farm.join("identity.json"), record.to_string()).unwrap();
}

#[test]
fn an_identity_is_named_wherever_its_record_is_and_looked_for_again_only_when_that_could_change() {
    let root = std::env::temp_dir().join(format!("event-names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let paths = LayoutPaths::build(&root.to_string_lossy());
    let identities = Path::new(&paths.identities_dir);
    write_record(&identities.join("work"), "client");
    displace(identities, "farmed", "office");
    let fs = DoorConfigFs(Arc::new(RealDoorFs));
    let mut reader = IdentityNameReader::new();
    let mut name = |id: &str| {
        let name = reader.name_of(&fs, &paths, id);
        (name, reader.resolves)
    };
    let named = |name: &str| Some(name.to_owned());
    assert_eq!(name("work"), (named("client"), 0));
    assert_eq!(name("farmed"), (named("office"), 1));
    assert_eq!(name("farmed"), (named("office"), 1));
    assert_eq!(name("late"), (None, 2));
    displace(identities, "late", "home");
    assert_eq!(name("late"), (named("home"), 3));

    // Another directory in its place, with the same entries, names another identity.
    let replacement = root.join("replacement");
    write_record(&replacement.join("work"), "client");
    displace(&replacement, "farmed", "elsewhere");
    displace(&replacement, "late", "home");
    assert_eq!(name("farmed"), (named("office"), 4));
    std::fs::rename(identities, root.join("old")).unwrap();
    std::fs::rename(&replacement, identities).unwrap();
    assert_eq!(name("farmed"), (named("elsewhere"), 5));
    std::fs::remove_dir_all(&root).unwrap();
}
