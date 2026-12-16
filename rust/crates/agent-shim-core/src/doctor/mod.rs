//! Offline configuration & runtime graph diagnostics (`agent-shim doctor`).
//!
//! Pure over pre-loaded raw files and OS/process probes so every section runs
//! identically in native binaries, unit tests, and `wasm32`.

pub mod checks;
pub mod format;
pub mod report;

#[cfg(test)]
mod tests;

pub use checks::{
    AllowlistDrift, AllowlistFileProblem, DaemonIdentity, DanglingFarmLink,
    DisplacedIdentityRecord, DoctorFarmLinksInput, DoctorHeadroomAllowlist,
    EARLIER_RELEASE_ALLOWLIST, EARLIER_RELEASE_ANTHROPIC_UPSTREAM, EarlierReleaseDaemon,
    FrontDoorListenerKind, FrontDoorListenerReading, FrontDoorLiveness, FrontDoorSessionSummary,
    FrontDoorSupervisorListing, HEADROOM_ALLOWLIST_FILE_FLAG, IdentityRecordFinding, ModelsFinding,
    ModelsFindingSeverity, PsRun, QuotaWindowName, RcSelfHostMintFacts, SIWC_PLAN_SCOPE,
    SharedLoginMembers, SiwcFile, SiwcGrant, UndeterminedFrontDoor, WindowReadFinding,
    codex_identity_findings, daemon_identity, describe_allowlist_drift,
    describe_shared_login_members, diagnose_allowlist_drift, earlier_release_allowlist_hash,
    expand_members, format_allowlist_file, front_door_liveness_from_ps, hash_allowlist,
    hash_allowlist_file, identity_record_findings, is_moving_git_source, job_window_read_findings,
    member_kind_of, models_findings, parse_allowlist_file, parse_front_door_supervisor_pids,
    parse_installed_commit, parse_siwc_file, pinned_git_commit, pool_window_read_findings,
    push_catalogue_redirect_finding, push_farm_link_findings, push_front_door,
    push_front_door_readings, push_headroom_allowlist, push_keychain_findings, push_name_finding,
    push_refused_allowlist_file, received_windows, shared_login_members,
};
pub use format::{SECTION_ORDER, format_doctor_report, section_title};
pub use report::{
    DOCTOR_SECTIONS, DOCTOR_SEVERITIES, DoctorBinaryDiscovery, DoctorClaudeShimInput,
    DoctorConfigProfileInput, DoctorFileInput, DoctorFinding, DoctorFrontDoorInput,
    DoctorHeadroomInput, DoctorIdentityInput, DoctorIdentityRecordsInput, DoctorPathResolution,
    DoctorProviderInput, DoctorReport, DoctorSection, DoctorSeverity, LEGACY_HOME_DIRNAME,
    RunDoctorParams, doctor_report_to_json, is_absent, run_doctor, tcp_port_era_record,
    unreadable_message,
};
