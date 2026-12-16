//! Exhaustive classification of every field in [`LayoutPaths`] with respect to
//! identity renames (`--move` vs name-only).
//!
//! Compile-time complete: [`classify_layout_paths`] destructures every field of
//! [`LayoutPaths`] without a wildcard (`..`), so adding a path to the layout
//! fails to compile until it is explicitly classified here.

use crate::paths::LayoutPaths;

/// How an identity rename affects a layout location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameLocation {
    /// Holds state keyed by identity directory id (`--move` migrates it;
    /// name-only rename leaves it untouched).
    Id,
    /// Holds references to identity display names (rewritten by both name-only
    /// rename and `--move`).
    Name,
    /// Contains neither identity names nor per-identity id files.
    Unaffected,
}

/// One [`LayoutPaths`] field paired with its runtime path and classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutPathLocation<'a> {
    pub field: &'a str,
    pub path: &'a str,
    pub location: NameLocation,
}

/// Compile-time table matching TS `IDENTITY_NAME_LOCATIONS` over every [`LayoutPaths`] field.
pub const IDENTITY_NAME_LOCATIONS: [(&str, NameLocation); 51] = [
    ("root", NameLocation::Id),
    ("identitiesDir", NameLocation::Name),
    ("configProfilesDir", NameLocation::Name),
    ("providersDir", NameLocation::Id),
    ("providerAliasesFile", NameLocation::Unaffected),
    ("directoryRulesFile", NameLocation::Name),
    ("activeIdentityFile", NameLocation::Name),
    ("globalConfigFile", NameLocation::Name),
    ("categoriesLocalFile", NameLocation::Unaffected),
    ("claudeShimFile", NameLocation::Unaffected),
    ("headroomDir", NameLocation::Unaffected),
    ("headroomStateFile", NameLocation::Unaffected),
    ("headroomRoutingFile", NameLocation::Unaffected),
    ("routeOverridesFile", NameLocation::Name),
    ("headroomLegacyStateFile", NameLocation::Unaffected),
    ("headroomAllowlistFile", NameLocation::Unaffected),
    ("headroomSocketDir", NameLocation::Unaffected),
    ("headroomLockFile", NameLocation::Unaffected),
    ("headroomSessionsDir", NameLocation::Unaffected),
    ("logsDir", NameLocation::Unaffected),
    ("headroomLogPath", NameLocation::Unaffected),
    ("frontdoorDir", NameLocation::Unaffected),
    ("frontdoorCaDir", NameLocation::Unaffected),
    ("frontdoorCaCertFile", NameLocation::Unaffected),
    ("frontdoorCaKeyFile", NameLocation::Unaffected),
    ("frontdoorCaBundlesDir", NameLocation::Unaffected),
    ("chatgptSignInFile", NameLocation::Unaffected),
    ("frontdoorStateFile", NameLocation::Unaffected),
    ("frontdoorLockFile", NameLocation::Unaffected),
    ("frontdoorControlTokenFile", NameLocation::Unaffected),
    ("frontdoorSessionsDir", NameLocation::Unaffected),
    ("frontdoorDirectRecordsDir", NameLocation::Unaffected),
    ("frontdoorDrainingDir", NameLocation::Unaffected),
    ("frontdoorRcCredentialsDir", NameLocation::Unaffected),
    ("frontdoorLogPath", NameLocation::Unaffected),
    ("usageDir", NameLocation::Unaffected),
    ("usageLogDir", NameLocation::Unaffected),
    ("usageSnapshotsDir", NameLocation::Id),
    ("statuslineDir", NameLocation::Unaffected),
    ("catalogueDir", NameLocation::Unaffected),
    ("usagePicksFile", NameLocation::Name),
    ("usageAnchorsFile", NameLocation::Id),
    ("usageJobsFile", NameLocation::Unaffected),
    ("jobLogsDir", NameLocation::Unaffected),
    ("identityRenamesDir", NameLocation::Unaffected),
    ("identityNameRenamesDir", NameLocation::Unaffected),
    ("launchesDir", NameLocation::Unaffected),
    ("launchControlDir", NameLocation::Unaffected),
    ("superviseDir", NameLocation::Id),
    ("modelMovesDir", NameLocation::Id),
    ("mcpPermissionsFile", NameLocation::Unaffected),
];

/// Exhaustively classifies all 51 fields of `paths`.
#[must_use]
pub fn classify_layout_paths(paths: &LayoutPaths) -> [LayoutPathLocation<'_>; 51] {
    let LayoutPaths {
        root,
        identities_dir,
        config_profiles_dir,
        providers_dir,
        provider_aliases_file,
        directory_rules_file,
        active_identity_file,
        global_config_file,
        categories_local_file,
        claude_shim_file,
        headroom_dir,
        headroom_state_file,
        headroom_routing_file,
        route_overrides_file,
        headroom_legacy_state_file,
        headroom_allowlist_file,
        headroom_socket_dir,
        headroom_lock_file,
        headroom_sessions_dir,
        logs_dir,
        headroom_log_path,
        frontdoor_dir,
        frontdoor_ca_dir,
        frontdoor_ca_cert_file,
        frontdoor_ca_key_file,
        frontdoor_ca_bundles_dir,
        chatgpt_sign_in_file,
        frontdoor_state_file,
        frontdoor_lock_file,
        frontdoor_control_token_file,
        frontdoor_sessions_dir,
        frontdoor_direct_records_dir,
        frontdoor_draining_dir,
        frontdoor_rc_credentials_dir,
        frontdoor_log_path,
        usage_dir,
        usage_log_dir,
        usage_snapshots_dir,
        statusline_dir,
        catalogue_dir,
        usage_picks_file,
        usage_anchors_file,
        usage_jobs_file,
        job_logs_dir,
        identity_renames_dir,
        identity_name_renames_dir,
        launches_dir,
        launch_control_dir,
        supervise_dir,
        model_moves_dir,
        mcp_permissions_file,
    } = paths;

    [
        LayoutPathLocation {
            field: "root",
            path: root,
            location: NameLocation::Id,
        },
        LayoutPathLocation {
            field: "identitiesDir",
            path: identities_dir,
            location: NameLocation::Name,
        },
        LayoutPathLocation {
            field: "configProfilesDir",
            path: config_profiles_dir,
            location: NameLocation::Name,
        },
        LayoutPathLocation {
            field: "providersDir",
            path: providers_dir,
            location: NameLocation::Id,
        },
        LayoutPathLocation {
            field: "providerAliasesFile",
            path: provider_aliases_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "directoryRulesFile",
            path: directory_rules_file,
            location: NameLocation::Name,
        },
        LayoutPathLocation {
            field: "activeIdentityFile",
            path: active_identity_file,
            location: NameLocation::Name,
        },
        LayoutPathLocation {
            field: "globalConfigFile",
            path: global_config_file,
            location: NameLocation::Name,
        },
        LayoutPathLocation {
            field: "categoriesLocalFile",
            path: categories_local_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "claudeShimFile",
            path: claude_shim_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomDir",
            path: headroom_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomStateFile",
            path: headroom_state_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomRoutingFile",
            path: headroom_routing_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "routeOverridesFile",
            path: route_overrides_file,
            location: NameLocation::Name,
        },
        LayoutPathLocation {
            field: "headroomLegacyStateFile",
            path: headroom_legacy_state_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomAllowlistFile",
            path: headroom_allowlist_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomSocketDir",
            path: headroom_socket_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomLockFile",
            path: headroom_lock_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomSessionsDir",
            path: headroom_sessions_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "logsDir",
            path: logs_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "headroomLogPath",
            path: headroom_log_path,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorDir",
            path: frontdoor_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorCaDir",
            path: frontdoor_ca_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorCaCertFile",
            path: frontdoor_ca_cert_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorCaKeyFile",
            path: frontdoor_ca_key_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorCaBundlesDir",
            path: frontdoor_ca_bundles_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "chatgptSignInFile",
            path: chatgpt_sign_in_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorStateFile",
            path: frontdoor_state_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorLockFile",
            path: frontdoor_lock_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorControlTokenFile",
            path: frontdoor_control_token_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorSessionsDir",
            path: frontdoor_sessions_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorDirectRecordsDir",
            path: frontdoor_direct_records_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorDrainingDir",
            path: frontdoor_draining_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorRcCredentialsDir",
            path: frontdoor_rc_credentials_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "frontdoorLogPath",
            path: frontdoor_log_path,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "usageDir",
            path: usage_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "usageLogDir",
            path: usage_log_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "usageSnapshotsDir",
            path: usage_snapshots_dir,
            location: NameLocation::Id,
        },
        LayoutPathLocation {
            field: "statuslineDir",
            path: statusline_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "catalogueDir",
            path: catalogue_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "usagePicksFile",
            path: usage_picks_file,
            location: NameLocation::Name,
        },
        LayoutPathLocation {
            field: "usageAnchorsFile",
            path: usage_anchors_file,
            location: NameLocation::Id,
        },
        LayoutPathLocation {
            field: "usageJobsFile",
            path: usage_jobs_file,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "jobLogsDir",
            path: job_logs_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "identityRenamesDir",
            path: identity_renames_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "identityNameRenamesDir",
            path: identity_name_renames_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "launchesDir",
            path: launches_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "launchControlDir",
            path: launch_control_dir,
            location: NameLocation::Unaffected,
        },
        LayoutPathLocation {
            field: "superviseDir",
            path: supervise_dir,
            location: NameLocation::Id,
        },
        LayoutPathLocation {
            field: "modelMovesDir",
            path: model_moves_dir,
            location: NameLocation::Id,
        },
        LayoutPathLocation {
            field: "mcpPermissionsFile",
            path: mcp_permissions_file,
            location: NameLocation::Unaffected,
        },
    ]
}
