//! Where the state root keeps each thing: every path under it, written once so a command and the code that reads a file agree on where it is.

use crate::path_join::join_path;

/// The name of the state root under the home directory.
pub const HOME_DIRNAME: &str = ".agent-shim";

/// The name the state root had before the rename, still used in place when it exists and the current one does not.
pub const LEGACY_HOME_DIRNAME: &str = ".claude-use";

/// Every path under the state root, named as the TypeScript names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutPaths {
    pub root: String,
    pub identities_dir: String,
    pub config_profiles_dir: String,
    pub providers_dir: String,
    pub provider_aliases_file: String,
    pub directory_rules_file: String,
    pub active_identity_file: String,
    pub global_config_file: String,
    pub categories_local_file: String,
    pub claude_shim_file: String,
    pub headroom_dir: String,
    pub headroom_state_file: String,
    pub headroom_routing_file: String,
    pub route_overrides_file: String,
    pub headroom_legacy_state_file: String,
    pub headroom_allowlist_file: String,
    pub headroom_socket_dir: String,
    pub headroom_lock_file: String,
    pub headroom_sessions_dir: String,
    pub logs_dir: String,
    pub headroom_log_path: String,
    pub frontdoor_dir: String,
    pub frontdoor_ca_dir: String,
    pub frontdoor_ca_cert_file: String,
    pub frontdoor_ca_key_file: String,
    pub frontdoor_ca_bundles_dir: String,
    pub chatgpt_sign_in_file: String,
    pub frontdoor_state_file: String,
    pub frontdoor_lock_file: String,
    pub frontdoor_control_token_file: String,
    pub frontdoor_sessions_dir: String,
    pub frontdoor_direct_records_dir: String,
    pub frontdoor_draining_dir: String,
    pub frontdoor_rc_credentials_dir: String,
    pub frontdoor_log_path: String,
    pub usage_dir: String,
    pub usage_log_dir: String,
    pub usage_snapshots_dir: String,
    pub statusline_dir: String,
    pub catalogue_dir: String,
    pub usage_picks_file: String,
    pub usage_anchors_file: String,
    pub usage_jobs_file: String,
    pub job_logs_dir: String,
    pub identity_renames_dir: String,
    pub identity_name_renames_dir: String,
    pub launches_dir: String,
    pub launch_control_dir: String,
    pub supervise_dir: String,
    pub model_moves_dir: String,
    pub mcp_permissions_file: String,
}

impl LayoutPaths {
    /// Every path under `root`.
    pub fn build(root: &str) -> Self {
        let under = |parts: &[&str]| {
            parts
                .iter()
                .fold(root.to_owned(), |path, part| join_path(&path, part))
        };
        Self {
            root: root.to_owned(),
            identities_dir: under(&["identities"]),
            config_profiles_dir: under(&["config-profiles"]),
            providers_dir: under(&["providers"]),
            provider_aliases_file: under(&["provider-aliases.json"]),
            directory_rules_file: under(&["directory-rules.json"]),
            active_identity_file: under(&["active-identity"]),
            global_config_file: under(&["config.json"]),
            categories_local_file: under(&["categories.local.json"]),
            claude_shim_file: under(&["claude-shim.json"]),
            headroom_dir: under(&["headroom"]),
            headroom_state_file: under(&["headroom", "state.json"]),
            headroom_routing_file: under(&["headroom", "routing.json"]),
            route_overrides_file: under(&["route-overrides.json"]),
            headroom_legacy_state_file: under(&["headroom", "state.v2.json"]),
            headroom_allowlist_file: under(&["headroom", "run", "allowlist.txt"]),
            headroom_socket_dir: under(&["headroom", "run"]),
            headroom_lock_file: under(&["headroom", "start.lock"]),
            headroom_sessions_dir: under(&["headroom", "sessions"]),
            logs_dir: under(&["logs"]),
            headroom_log_path: under(&["logs", "headroom.log"]),
            frontdoor_dir: under(&["frontdoor"]),
            frontdoor_ca_dir: under(&["frontdoor", "ca"]),
            frontdoor_ca_cert_file: under(&["frontdoor", "ca", "ca.pem"]),
            frontdoor_ca_key_file: under(&["frontdoor", "ca", "ca.key"]),
            frontdoor_ca_bundles_dir: under(&["frontdoor", "ca", "bundles"]),
            chatgpt_sign_in_file: under(&["codex", "chatgpt-sign-in.json"]),
            frontdoor_state_file: under(&["frontdoor", "state.json"]),
            frontdoor_lock_file: under(&["frontdoor", "start.lock"]),
            frontdoor_control_token_file: under(&["frontdoor", "control-token"]),
            frontdoor_sessions_dir: under(&["frontdoor", "sessions"]),
            frontdoor_direct_records_dir: under(&["frontdoor", "direct"]),
            frontdoor_draining_dir: under(&["frontdoor", "draining"]),
            frontdoor_rc_credentials_dir: under(&["frontdoor", "rc-credentials"]),
            frontdoor_log_path: under(&["logs", "frontdoor.log"]),
            usage_dir: under(&["usage"]),
            usage_log_dir: under(&["usage", "log"]),
            usage_snapshots_dir: under(&["usage", "snapshots"]),
            statusline_dir: under(&["statusline"]),
            catalogue_dir: under(&["catalogues"]),
            usage_picks_file: under(&["usage", "picks.json"]),
            usage_anchors_file: under(&["usage", "anchors.json"]),
            usage_jobs_file: under(&["usage", "jobs.json"]),
            job_logs_dir: under(&["logs", "jobs"]),
            identity_renames_dir: under(&["identity-renames"]),
            identity_name_renames_dir: under(&["identity-name-renames"]),
            launches_dir: under(&["launches"]),
            launch_control_dir: under(&["launch-control"]),
            supervise_dir: under(&["supervise"]),
            model_moves_dir: under(&["model-moves"]),
            mcp_permissions_file: under(&["mcp", "permissions.json"]),
        }
    }

    /// The paths as the JSON a corpus case records, under the names the TypeScript gives them.
    pub fn to_json(&self) -> serde_json::Value {
        let fields: [(&str, &String); 51] = [
            ("root", &self.root),
            ("identitiesDir", &self.identities_dir),
            ("configProfilesDir", &self.config_profiles_dir),
            ("providersDir", &self.providers_dir),
            ("providerAliasesFile", &self.provider_aliases_file),
            ("directoryRulesFile", &self.directory_rules_file),
            ("activeIdentityFile", &self.active_identity_file),
            ("globalConfigFile", &self.global_config_file),
            ("categoriesLocalFile", &self.categories_local_file),
            ("claudeShimFile", &self.claude_shim_file),
            ("headroomDir", &self.headroom_dir),
            ("headroomStateFile", &self.headroom_state_file),
            ("headroomRoutingFile", &self.headroom_routing_file),
            ("routeOverridesFile", &self.route_overrides_file),
            ("headroomLegacyStateFile", &self.headroom_legacy_state_file),
            ("headroomAllowlistFile", &self.headroom_allowlist_file),
            ("headroomSocketDir", &self.headroom_socket_dir),
            ("headroomLockFile", &self.headroom_lock_file),
            ("headroomSessionsDir", &self.headroom_sessions_dir),
            ("logsDir", &self.logs_dir),
            ("headroomLogPath", &self.headroom_log_path),
            ("frontdoorDir", &self.frontdoor_dir),
            ("frontdoorCaDir", &self.frontdoor_ca_dir),
            ("frontdoorCaCertFile", &self.frontdoor_ca_cert_file),
            ("frontdoorCaKeyFile", &self.frontdoor_ca_key_file),
            ("frontdoorCaBundlesDir", &self.frontdoor_ca_bundles_dir),
            ("chatgptSignInFile", &self.chatgpt_sign_in_file),
            ("frontdoorStateFile", &self.frontdoor_state_file),
            ("frontdoorLockFile", &self.frontdoor_lock_file),
            (
                "frontdoorControlTokenFile",
                &self.frontdoor_control_token_file,
            ),
            ("frontdoorSessionsDir", &self.frontdoor_sessions_dir),
            (
                "frontdoorDirectRecordsDir",
                &self.frontdoor_direct_records_dir,
            ),
            ("frontdoorDrainingDir", &self.frontdoor_draining_dir),
            (
                "frontdoorRcCredentialsDir",
                &self.frontdoor_rc_credentials_dir,
            ),
            ("frontdoorLogPath", &self.frontdoor_log_path),
            ("usageDir", &self.usage_dir),
            ("usageLogDir", &self.usage_log_dir),
            ("usageSnapshotsDir", &self.usage_snapshots_dir),
            ("statuslineDir", &self.statusline_dir),
            ("catalogueDir", &self.catalogue_dir),
            ("usagePicksFile", &self.usage_picks_file),
            ("usageAnchorsFile", &self.usage_anchors_file),
            ("usageJobsFile", &self.usage_jobs_file),
            ("jobLogsDir", &self.job_logs_dir),
            ("identityRenamesDir", &self.identity_renames_dir),
            ("identityNameRenamesDir", &self.identity_name_renames_dir),
            ("launchesDir", &self.launches_dir),
            ("launchControlDir", &self.launch_control_dir),
            ("superviseDir", &self.supervise_dir),
            ("modelMovesDir", &self.model_moves_dir),
            ("mcpPermissionsFile", &self.mcp_permissions_file),
        ];
        serde_json::Value::Object(
            fields
                .iter()
                .map(|(name, path)| ((*name).to_owned(), serde_json::Value::from((*path).clone())))
                .collect(),
        )
    }
}

/// The state root: `AGENT_SHIM_HOME` when set and not empty, else `.agent-shim` under the home directory, else the older `.claude-use` when only that one exists as a directory.
pub fn resolve_agent_shim_home(
    env: &dyn Fn(&str) -> Option<String>,
    home: &str,
    is_directory: &dyn Fn(&str) -> bool,
) -> String {
    if let Some(from_env) = env("AGENT_SHIM_HOME").filter(|value| !value.is_empty()) {
        return from_env;
    }
    let current = join_path(home, HOME_DIRNAME);
    let legacy = join_path(home, LEGACY_HOME_DIRNAME);
    if !is_directory(&current) && is_directory(&legacy) {
        legacy
    } else {
        current
    }
}
