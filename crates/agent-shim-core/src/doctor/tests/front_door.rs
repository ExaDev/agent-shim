//! What doctor says of the front door's supervisors and listeners, and of headroom's allowlist file, which has to admit the serving door.

use super::*;

const SERVING: u32 = 301;
const SUPERSEDED: u32 = 302;
const OTHER: u32 = 303;
const HEADROOM_SUPERVISOR: u32 = 11;
const HEADROOM_DAEMON: u32 = 12;
const DOOR_ORIGIN: &str = "http://127.0.0.1:50123";
const MOVED_ORIGIN: &str = "http://127.0.0.1:50999";
const ALLOWLIST: &str = "/agent-shim/headroom/allowlist.txt";

/// A healthy installation with the front door and headroom given, as doctor reports it.
fn report(
    front_door: Option<DoctorFrontDoorInput>,
    headroom: Option<DoctorHeadroomInput<'_>>,
) -> DoctorReport {
    let env = BTreeMap::new();
    let absent = base_file("/h/absent.json");
    let bin = DoctorBinaryDiscovery::Ok(DiscoveredClaudeBinary {
        path: "/usr/local/bin/claude".to_owned(),
        source: VersionSource::VersionsDir,
        version: Some("2.1.335".to_owned()),
    });
    let shim = DoctorClaudeShimInput {
        state: None,
        target_exists: false,
        problem: None,
    };
    let resolution = DoctorPathResolution {
        own_executable_path: "/usr/local/bin/agent-shim".to_owned(),
        agent_shim: PathShadowStatus::Ok,
        claude: None,
    };
    let mut params = minimal_params(
        &env,
        &absent,
        &absent,
        &absent,
        &absent,
        &bin,
        &shim,
        &resolution,
        &absent,
    );
    params.front_door = front_door;
    if let Some(headroom) = headroom {
        params.headroom = headroom;
    }
    run_doctor(&params)
}

/// A door whose state file names `registered`, among the supervisors `pids`.
fn door(registered: Option<u32>, pids: &[u32]) -> DoctorFrontDoorInput {
    DoctorFrontDoorInput {
        state: DoctorFileInput {
            raw: registered.map(|pid| json!({ "supervisorPid": pid }).to_string()),
            ..base_file("/agent-shim/frontdoor/state.json")
        },
        supervisors: FrontDoorSupervisorListing::Ok {
            pids: pids.to_vec(),
        },
        live_sessions: vec![],
        draining: vec![],
        listeners: None,
        rc_self_host_mint: None,
    }
}

/// The severity, subject and message of each finding of `section`.
fn findings(
    report: &DoctorReport,
    section: DoctorSection,
) -> Vec<(DoctorSeverity, Option<&str>, &str)> {
    report
        .findings
        .iter()
        .filter(|finding| finding.section == section)
        .map(|finding| {
            let subject = finding.subject.as_deref();
            (finding.severity, subject, finding.message.as_str())
        })
        .collect()
}

#[test]
fn nothing_is_said_of_the_door_where_processes_cannot_be_listed() {
    assert!(findings(&report(None, None), DoctorSection::Frontdoor).is_empty());
}

#[test]
fn one_supervisor_or_none_is_healthy() {
    for door in [door(Some(SERVING), &[SERVING]), door(None, &[])] {
        let report = report(Some(door), None);
        let found = findings(&report, DoctorSection::Frontdoor);
        assert!(
            matches!(found[..], [(DoctorSeverity::Pass, None, _)]),
            "{found:?}"
        );
        assert!(report.ok);
    }
}

#[test]
fn a_mint_no_one_identity_holds_fails_with_the_command_that_replaces_it() {
    let with = |attributable, holders| {
        let mint = RcSelfHostMintFacts {
            attributable,
            holders,
        };
        let door = DoctorFrontDoorInput {
            rc_self_host_mint: Some(mint),
            ..door(Some(SERVING), &[SERVING])
        };
        report(Some(door), None)
    };
    for (holders, why) in [
        (0, "no identity holds it"),
        (2, "more than one identity holds it"),
    ] {
        let report = with(false, Some(holders));
        let found = findings(&report, DoctorSection::Frontdoor);
        let failed = found
            .iter()
            .find(|(severity, ..)| *severity == DoctorSeverity::Fail)
            .expect("a failure");
        for part in [
            "The self-hosted Remote Control credential was minted before the door recorded its identity",
            why,
            "agent-shim frontdoor rc selfhost mint <identity>",
        ] {
            assert!(failed.2.contains(part), "{part}: {}", failed.2);
        }
    }
    let attributed = with(true, None);
    let found = findings(&attributed, DoctorSection::Frontdoor);
    assert!(
        matches!(found[..], [(DoctorSeverity::Pass, ..)]),
        "{found:?}"
    );
}

#[test]
fn a_draining_supervisor_is_warned_of_and_is_no_duplicate() {
    let beside = DoctorFrontDoorInput {
        draining: vec![SUPERSEDED],
        ..door(Some(SERVING), &[SERVING, SUPERSEDED])
    };
    let beside_report = report(Some(beside), None);
    let found = findings(&beside_report, DoctorSection::Frontdoor);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(
        (found[0].0, found[0].1),
        (DoctorSeverity::Warn, Some("302"))
    );
    assert!(found[0].2.contains("draining"), "{found:?}");
    assert_eq!((found[1].0, found[1].1), (DoctorSeverity::Pass, None));
    assert!(found[1].2.contains("pid 301"), "{found:?}");
    assert!(beside_report.ok);

    let alone = DoctorFrontDoorInput {
        draining: vec![SUPERSEDED],
        ..door(None, &[SUPERSEDED])
    };
    let alone_report = report(Some(alone), None);
    let found = findings(&alone_report, DoctorSection::Frontdoor);
    assert_eq!(found[0].0, DoctorSeverity::Warn);
    assert_eq!(
        found[1],
        (
            DoctorSeverity::Pass,
            None,
            "No front door supervisor is serving."
        )
    );
}

#[test]
fn each_superseded_supervisor_fails_with_the_command_that_stops_it() {
    let report = report(
        Some(door(Some(SERVING), &[SERVING, SUPERSEDED, OTHER])),
        None,
    );
    let found = findings(&report, DoctorSection::Frontdoor);
    assert_eq!(found.len(), 2, "{found:?}");
    for (finding, pid) in found.iter().zip(["302", "303"]) {
        assert_eq!((finding.0, finding.1), (DoctorSeverity::Fail, Some(pid)));
        assert!(finding.2.contains(&format!("kill {pid}")), "{finding:?}");
        assert!(finding.2.contains("pid 301"), "{finding:?}");
    }
    assert!(!report.ok);
}

#[test]
fn a_superseded_supervisor_that_still_serves_launches_is_only_warned_of() {
    let launch = |pid, supervisor_pid| FrontDoorSessionSummary {
        pid,
        started_at: 0,
        supervisor_pid: Some(supervisor_pid),
    };
    let door = DoctorFrontDoorInput {
        live_sessions: vec![launch(9001, SUPERSEDED), launch(9002, SERVING)],
        ..door(Some(SERVING), &[SERVING, SUPERSEDED, OTHER])
    };
    let report = report(Some(door), None);
    let found = findings(&report, DoctorSection::Frontdoor);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(
        found[0],
        (
            DoctorSeverity::Warn,
            Some("302"),
            "Front door supervisor pid 302 has been superseded by pid 301 and still serves 1 launch registered against it; it exits once they end."
        )
    );
    assert_eq!(
        (found[1].0, found[1].1),
        (DoctorSeverity::Fail, Some("303"))
    );
    assert!(!report.ok);
}

#[test]
fn every_supervisor_fails_when_the_state_file_names_none_of_them() {
    let report = report(Some(door(Some(999), &[SERVING, SUPERSEDED])), None);
    let found = findings(&report, DoctorSection::Frontdoor);
    let named: Vec<_> = found.iter().map(|finding| (finding.0, finding.1)).collect();
    assert_eq!(
        named,
        [
            (DoctorSeverity::Fail, Some("301")),
            (DoctorSeverity::Fail, Some("302"))
        ]
    );
    assert!(
        found[0].2.contains("names no running supervisor"),
        "{found:?}"
    );
}

#[test]
fn a_process_table_that_cannot_be_read_is_only_warned_of() {
    let door = DoctorFrontDoorInput {
        supervisors: FrontDoorSupervisorListing::Err("ps exited 1".to_owned()),
        ..door(None, &[])
    };
    let report = report(Some(door), None);
    let found = findings(&report, DoctorSection::Frontdoor);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, DoctorSeverity::Warn);
    assert!(found[0].2.contains("ps exited 1"), "{found:?}");
    assert!(report.ok);
}

#[test]
fn a_listener_passes_with_its_time_and_fails_with_what_it_cuts_off() {
    for (ok, reason, elapsed_ms, severity, parts) in [
        (
            true,
            None,
            12.4,
            DoctorSeverity::Pass,
            ["connect listener on 127.0.0.1:4200 accepted a probe in 12 ms"; 2],
        ),
        (
            false,
            Some("no connection accepted within 2000ms"),
            2000.0,
            DoctorSeverity::Fail,
            ["every plain OAuth session", "agent-shim frontdoor restart"],
        ),
    ] {
        let door = DoctorFrontDoorInput {
            listeners: Some(vec![FrontDoorListenerReading {
                listener: FrontDoorListenerKind::Connect,
                port: 4200,
                ok,
                reason: reason.map(str::to_owned),
                elapsed_ms,
            }]),
            ..door(Some(SERVING), &[SERVING])
        };
        let report = report(Some(door), None);
        let found = findings(&report, DoctorSection::Frontdoor);
        for part in parts {
            assert!(
                found
                    .iter()
                    .any(|finding| finding.0 == severity && finding.2.contains(part)),
                "{part}: {found:?}"
            );
        }
    }
}

/// An allowlist file with nothing to say of it.
fn allowlist() -> DoctorHeadroomAllowlist {
    DoctorHeadroomAllowlist {
        drift: None,
        file: ALLOWLIST.to_owned(),
        log_path: "/agent-shim/logs/headroom.log".to_owned(),
        undetermined_front_doors: vec![],
        file_problem: None,
    }
}

fn drifted(missing: &[&str], stale: &[&str], hash_lags: bool) -> DoctorHeadroomAllowlist {
    let owned = |origins: &[&str]| origins.iter().map(|&origin| origin.to_owned()).collect();
    DoctorHeadroomAllowlist {
        drift: Some(AllowlistDrift::File {
            missing_from_file: owned(missing),
            stale_in_file: owned(stale),
            hash_lags,
        }),
        ..allowlist()
    }
}

/// What is said of headroom when its state file holds `state` and the processes `running` are, and whether doctor is satisfied.
fn said_of(
    allowlist: DoctorHeadroomAllowlist,
    state: &serde_json::Value,
    running: &[u32],
) -> (bool, Vec<(DoctorSeverity, String)>) {
    let headroom = DoctorHeadroomInput {
        state: DoctorFileInput {
            raw: Some(state.to_string()),
            ..base_file("/agent-shim/headroom/state.json")
        },
        is_running: &|pid| running.contains(&pid),
        allowlist: Some(allowlist),
    };
    let report = report(None, Some(headroom));
    let said = findings(&report, DoctorSection::Headroom)
        .into_iter()
        .filter(|(severity, ..)| *severity != DoctorSeverity::Pass)
        .map(|(severity, _, message)| (severity, message.to_owned()))
        .collect();
    (report.ok, said)
}

/// What is said while the daemon serves.
fn said(allowlist: DoctorHeadroomAllowlist) -> (bool, Vec<(DoctorSeverity, String)>) {
    said_of(
        allowlist,
        &serving_state(),
        &[HEADROOM_SUPERVISOR, HEADROOM_DAEMON],
    )
}

fn serving_state() -> serde_json::Value {
    json!({ "supervisorPid": HEADROOM_SUPERVISOR, "headroomPid": HEADROOM_DAEMON, "socketPath": "/agent-shim/headroom/run/8123.sock" })
}

#[test]
fn an_allowlist_that_refuses_launches_fails_and_says_what_rewrites_it() {
    let earlier = DoctorHeadroomAllowlist {
        drift: Some(AllowlistDrift::EarlierRelease),
        ..allowlist()
    };
    let missing = || drifted(&[DOOR_ORIGIN], &[MOVED_ORIGIN], true);
    let alive = &[HEADROOM_SUPERVISOR, HEADROOM_DAEMON][..];
    for (allowlist, running, parts) in [
        (
            missing(),
            alive,
            &[
                "/agent-shim/headroom/allowlist.txt lacks http://127.0.0.1:50123",
                "live front doors' direct origins",
                "supervisor 11 rewrites the file on its next tick",
                "/agent-shim/logs/headroom.log",
            ][..],
        ),
        (drifted(&[], &[], true), alive, &["has not yet recorded"]),
        (
            missing(),
            &[HEADROOM_DAEMON],
            &[
                "the supervisor is not running, so nothing rewrites the file until the next launch through headroom starts one",
            ],
        ),
        (
            earlier,
            alive,
            &[
                "started by an earlier release with an allowlist fixed at start; it restarts once its sessions end",
            ],
        ),
    ] {
        let (ok, said) = said_of(allowlist, &serving_state(), running);
        assert!(!ok, "{said:?}");
        let failed: Vec<_> = said
            .iter()
            .filter(|(severity, _)| *severity == DoctorSeverity::Fail)
            .collect();
        assert_eq!(failed.len(), 1, "{said:?}");
        for part in parts {
            assert!(failed[0].1.contains(part), "{part}: {said:?}");
        }
    }
}

#[test]
fn an_allowlist_that_still_serves_is_only_warned_of() {
    let (ok, stale) = said(drifted(&[], &[MOVED_ORIGIN], false));
    assert!(ok, "{stale:?}");
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert!(
        stale[0].1.contains("still lists http://127.0.0.1:50999"),
        "{stale:?}"
    );

    let undetermined = DoctorHeadroomAllowlist {
        undetermined_front_doors: vec![UndeterminedFrontDoor {
            pid: 7004,
            origin: MOVED_ORIGIN.to_owned(),
            reason: "ps timed out".to_owned(),
        }],
        ..allowlist()
    };
    assert_eq!(
        said(undetermined),
        (
            true,
            vec![(
                DoctorSeverity::Warn,
                "Could not tell whether front door 7004 is still running (ps timed out), so headroom keeps admitting its direct origin http://127.0.0.1:50999 until a later read can.".to_owned()
            )]
        )
    );
    assert_eq!(said(allowlist()), (true, vec![]));
}

fn broken(message: &str, repairable: bool) -> DoctorHeadroomAllowlist {
    DoctorHeadroomAllowlist {
        file_problem: Some(AllowlistFileProblem {
            message: message.to_owned(),
            repairable,
        }),
        ..allowlist()
    }
}

#[test]
fn an_allowlist_others_can_reach_is_warned_of_when_the_supervisor_repairs_it() {
    assert_eq!(
        said(broken("the directory has mode 0775", true)),
        (
            true,
            vec![(
                DoctorSeverity::Warn,
                "Headroom's allowlist file breaks agent-shim's owner-only rule for it: the directory has mode 0775. Its supervisor repairs this on its next tick, and stops the daemon if it cannot.".to_owned()
            )]
        )
    );
    // The next supervisor repairs it before it serves.
    let (_, unserved) = said_of(broken("the file does not exist", true), &json!({}), &[]);
    assert!(
        unserved
            .iter()
            .all(|(_, message)| !message.contains("allowlist file")),
        "{unserved:?}"
    );
}

#[test]
fn an_allowlist_headroom_refuses_and_no_supervisor_can_repair_fails() {
    let problem = "the directory /home/user is writable by others; run `chmod go-w /home/user`";
    let refused = format!(
        "Headroom refuses its allowlist file, so it admits nothing and every provider request through headroom fails: {problem}."
    );
    // Every later start stops over it too, so it fails while nothing runs.
    let stopped = json!({ "lastError": format!("headroom would refuse its allowlist file, and agent-shim cannot repair it: {problem}") });
    for (ok, said) in [
        said(broken(problem, false)),
        said_of(broken(problem, false), &stopped, &[]),
    ] {
        assert!(!ok);
        let failed: Vec<_> = said
            .iter()
            .filter(|(severity, _)| *severity == DoctorSeverity::Fail)
            .map(|(_, message)| message)
            .collect();
        assert_eq!(failed, [&refused]);
    }
}
