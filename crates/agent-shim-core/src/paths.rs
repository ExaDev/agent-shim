//! Where the state root keeps each thing: every path under it, written once so a command and the code that reads a file agree on where it is.

use crate::path_join::join_path;

/// The name of the state root under the home directory.
pub const HOME_DIRNAME: &str = ".agent-shim";

/// The name the state root had before the rename, still used in place when it exists and the current one does not.
pub const LEGACY_HOME_DIRNAME: &str = ".claude-use";

/// Environment variable naming the active agent-shim identity when exposed to downstream session tools.
pub const ENV_IDENTITY_ID: &str = "AGENT_SHIM_IDENTITY_ID";

/// Environment variable overriding the agent-shim state root directory.
pub const ENV_STATE_ROOT: &str = "AGENT_SHIM_HOME";

/// Environment variable pinning the exact Claude Code identity configuration directory (Keychain-sensitive, never relocated).
pub const ENV_CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

/// Environment variable naming the active Claude Code task list root for multi-identity scoping.
pub const ENV_CLAUDE_CODE_TASK_LIST_ID: &str = "CLAUDE_CODE_TASK_LIST_ID";

/// Where each path of the layout sits under the state root, as the path segments between them: the one place the layout's shape is written, which `LayoutPaths::build` joins with POSIX separators and a host joins with its own, so Windows gets its own separators from the host and not from here. The names are the ones the TypeScript gives the fields.
pub const SEGMENTS: [(&str, &[&str]); 50] = [
    ("identitiesDir", &["identities"]),
    ("configProfilesDir", &["config-profiles"]),
    ("providersDir", &["providers"]),
    ("providerAliasesFile", &["provider-aliases.json"]),
    ("directoryRulesFile", &["directory-rules.json"]),
    ("activeIdentityFile", &["active-identity"]),
    ("globalConfigFile", &["config.json"]),
    ("categoriesLocalFile", &["categories.local.json"]),
    ("claudeShimFile", &["claude-shim.json"]),
    ("headroomDir", &["headroom"]),
    ("headroomStateFile", &["headroom", "state.json"]),
    ("headroomRoutingFile", &["headroom", "routing.json"]),
    ("routeOverridesFile", &["route-overrides.json"]),
    ("headroomLegacyStateFile", &["headroom", "state.v2.json"]),
    (
        "headroomAllowlistFile",
        &["headroom", "run", "allowlist.txt"],
    ),
    ("headroomSocketDir", &["headroom", "run"]),
    ("headroomLockFile", &["headroom", "start.lock"]),
    ("headroomSessionsDir", &["headroom", "sessions"]),
    ("logsDir", &["logs"]),
    ("headroomLogPath", &["logs", "headroom.log"]),
    ("frontdoorDir", &["frontdoor"]),
    ("frontdoorCaDir", &["frontdoor", "ca"]),
    ("frontdoorCaCertFile", &["frontdoor", "ca", "ca.pem"]),
    ("frontdoorCaKeyFile", &["frontdoor", "ca", "ca.key"]),
    ("frontdoorCaBundlesDir", &["frontdoor", "ca", "bundles"]),
    ("chatgptSignInFile", &["codex", "chatgpt-sign-in.json"]),
    ("frontdoorStateFile", &["frontdoor", "state.json"]),
    ("frontdoorLockFile", &["frontdoor", "start.lock"]),
    ("frontdoorControlTokenFile", &["frontdoor", "control-token"]),
    ("frontdoorSessionsDir", &["frontdoor", "sessions"]),
    ("frontdoorDirectRecordsDir", &["frontdoor", "direct"]),
    ("frontdoorDrainingDir", &["frontdoor", "draining"]),
    (
        "frontdoorRcCredentialsDir",
        &["frontdoor", "rc-credentials"],
    ),
    ("frontdoorLogPath", &["logs", "frontdoor.log"]),
    ("usageDir", &["usage"]),
    ("usageLogDir", &["usage", "log"]),
    ("usageSnapshotsDir", &["usage", "snapshots"]),
    ("statuslineDir", &["statusline"]),
    ("catalogueDir", &["catalogues"]),
    ("usagePicksFile", &["usage", "picks.json"]),
    ("usageAnchorsFile", &["usage", "anchors.json"]),
    ("usageJobsFile", &["usage", "jobs.json"]),
    ("jobLogsDir", &["logs", "jobs"]),
    ("identityRenamesDir", &["identity-renames"]),
    ("identityNameRenamesDir", &["identity-name-renames"]),
    ("launchesDir", &["launches"]),
    ("launchControlDir", &["launch-control"]),
    ("superviseDir", &["supervise"]),
    ("modelMovesDir", &["model-moves"]),
    ("mcpPermissionsFile", &["mcp", "permissions.json"]),
];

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
        let under = |name: &str| {
            let (_, parts) = SEGMENTS
                .iter()
                .find(|(field, _)| *field == name)
                .expect("every field `build` names is in SEGMENTS, which a test checks");
            parts
                .iter()
                .fold(root.to_owned(), |path, part| join_path(&path, part))
        };
        Self {
            root: root.to_owned(),
            identities_dir: under("identitiesDir"),
            config_profiles_dir: under("configProfilesDir"),
            providers_dir: under("providersDir"),
            provider_aliases_file: under("providerAliasesFile"),
            directory_rules_file: under("directoryRulesFile"),
            active_identity_file: under("activeIdentityFile"),
            global_config_file: under("globalConfigFile"),
            categories_local_file: under("categoriesLocalFile"),
            claude_shim_file: under("claudeShimFile"),
            headroom_dir: under("headroomDir"),
            headroom_state_file: under("headroomStateFile"),
            headroom_routing_file: under("headroomRoutingFile"),
            route_overrides_file: under("routeOverridesFile"),
            headroom_legacy_state_file: under("headroomLegacyStateFile"),
            headroom_allowlist_file: under("headroomAllowlistFile"),
            headroom_socket_dir: under("headroomSocketDir"),
            headroom_lock_file: under("headroomLockFile"),
            headroom_sessions_dir: under("headroomSessionsDir"),
            logs_dir: under("logsDir"),
            headroom_log_path: under("headroomLogPath"),
            frontdoor_dir: under("frontdoorDir"),
            frontdoor_ca_dir: under("frontdoorCaDir"),
            frontdoor_ca_cert_file: under("frontdoorCaCertFile"),
            frontdoor_ca_key_file: under("frontdoorCaKeyFile"),
            frontdoor_ca_bundles_dir: under("frontdoorCaBundlesDir"),
            chatgpt_sign_in_file: under("chatgptSignInFile"),
            frontdoor_state_file: under("frontdoorStateFile"),
            frontdoor_lock_file: under("frontdoorLockFile"),
            frontdoor_control_token_file: under("frontdoorControlTokenFile"),
            frontdoor_sessions_dir: under("frontdoorSessionsDir"),
            frontdoor_direct_records_dir: under("frontdoorDirectRecordsDir"),
            frontdoor_draining_dir: under("frontdoorDrainingDir"),
            frontdoor_rc_credentials_dir: under("frontdoorRcCredentialsDir"),
            frontdoor_log_path: under("frontdoorLogPath"),
            usage_dir: under("usageDir"),
            usage_log_dir: under("usageLogDir"),
            usage_snapshots_dir: under("usageSnapshotsDir"),
            statusline_dir: under("statuslineDir"),
            catalogue_dir: under("catalogueDir"),
            usage_picks_file: under("usagePicksFile"),
            usage_anchors_file: under("usageAnchorsFile"),
            usage_jobs_file: under("usageJobsFile"),
            job_logs_dir: under("jobLogsDir"),
            identity_renames_dir: under("identityRenamesDir"),
            identity_name_renames_dir: under("identityNameRenamesDir"),
            launches_dir: under("launchesDir"),
            launch_control_dir: under("launchControlDir"),
            supervise_dir: under("superviseDir"),
            model_moves_dir: under("modelMovesDir"),
            mcp_permissions_file: under("mcpPermissionsFile"),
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

/// Which state root applies, given the facts the host looked up and the two candidate paths it joined, in its own separators: `from_env` (`AGENT_SHIM_HOME`) when set and not empty, else the older root when only that one exists as a directory, else the current one.
///
/// The former root is used where it stands, never moved: macOS Claude Code names each identity's Keychain entry after a hash of its exact configuration directory, so a relocation would sign every identity out.
pub fn choose_agent_shim_home(
    from_env: Option<&str>,
    current: &str,
    legacy: &str,
    current_is_directory: bool,
    legacy_is_directory: bool,
) -> String {
    if let Some(from_env) = from_env.filter(|value| !value.is_empty()) {
        return from_env.to_owned();
    }
    if !current_is_directory && legacy_is_directory {
        legacy.to_owned()
    } else {
        current.to_owned()
    }
}

/// The state root: `AGENT_SHIM_HOME` when set and not empty, else `.agent-shim` under the home directory, else the older `.claude-use` when only that one exists as a directory.
pub fn resolve_agent_shim_home(
    env: &dyn Fn(&str) -> Option<String>,
    home: &str,
    is_directory: &dyn Fn(&str) -> bool,
) -> String {
    let current = join_path(home, HOME_DIRNAME);
    let legacy = join_path(home, LEGACY_HOME_DIRNAME);
    choose_agent_shim_home(
        env(ENV_STATE_ROOT).as_deref(),
        &current,
        &legacy,
        is_directory(&current),
        is_directory(&legacy),
    )
}

#[cfg(test)]
mod env_contract_tests {
    use super::*;

    #[test]
    fn identity_env_contract_constants_match_specification() {
        assert_eq!(ENV_IDENTITY_ID, "AGENT_SHIM_IDENTITY_ID");
        assert_eq!(ENV_STATE_ROOT, "AGENT_SHIM_HOME");
        assert_eq!(ENV_CLAUDE_CONFIG_DIR, "CLAUDE_CONFIG_DIR");
        assert_eq!(ENV_CLAUDE_CODE_TASK_LIST_ID, "CLAUDE_CODE_TASK_LIST_ID");
    }

    #[test]
    fn resolves_state_root_preserving_legacy_root_in_place() {
        let env_set = |key: &str| (key == ENV_STATE_ROOT).then(|| "/custom/agent-shim".to_owned());
        assert_eq!(
            resolve_agent_shim_home(&env_set, "/Users/alice", &|_| false),
            "/custom/agent-shim"
        );

        let env_empty = |key: &str| (key == ENV_STATE_ROOT).then(String::new);
        assert_eq!(
            resolve_agent_shim_home(&env_empty, "/Users/alice", &|path| {
                path == "/Users/alice/.claude-use"
            }),
            "/Users/alice/.claude-use"
        );
        assert_eq!(
            resolve_agent_shim_home(&env_empty, "/Users/alice", &|_| true),
            "/Users/alice/.agent-shim"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_names_each_field_of_the_layout_once_and_nothing_else() {
        let layout = LayoutPaths::build("/root").to_json();
        let fields: Vec<&str> = layout
            .as_object()
            .expect("the layout is an object")
            .keys()
            .map(String::as_str)
            .filter(|name| *name != "root")
            .collect();
        let mut named: Vec<&str> = SEGMENTS.iter().map(|(name, _)| *name).collect();
        named.sort_unstable();
        let mut expected = fields.clone();
        expected.sort_unstable();
        assert_eq!(named, expected);
    }

    #[test]
    fn a_field_is_its_segments_joined_under_the_root() {
        let layout = LayoutPaths::build("/state");
        let json = layout.to_json();
        for (name, parts) in SEGMENTS {
            assert!(!parts.is_empty(), "{name} has no segments");
            assert_eq!(
                json[name].as_str().expect("a path"),
                format!("/state/{}", parts.join("/")),
                "{name}"
            );
        }
    }

    #[test]
    fn the_environment_wins_when_it_is_set_and_not_empty() {
        assert_eq!(
            choose_agent_shim_home(Some("/state"), "/h/.a", "/h/.b", false, true),
            "/state"
        );
        assert_eq!(
            choose_agent_shim_home(Some(""), "/h/.a", "/h/.b", false, true),
            "/h/.b"
        );
        assert_eq!(
            choose_agent_shim_home(None, "/h/.a", "/h/.b", true, true),
            "/h/.a"
        );
    }

    #[test]
    fn the_older_root_is_used_only_when_the_current_one_is_absent_and_it_exists() {
        assert_eq!(
            choose_agent_shim_home(None, "/h/.a", "/h/.b", false, true),
            "/h/.b"
        );
        assert_eq!(
            choose_agent_shim_home(None, "/h/.a", "/h/.b", false, false),
            "/h/.a"
        );
        assert_eq!(
            choose_agent_shim_home(None, "/h/.a", "/h/.b", true, false),
            "/h/.a"
        );
    }

    #[test]
    fn the_closure_form_joins_the_home_and_asks_about_each_candidate() {
        let env = |_: &str| None;
        let only_legacy = |path: &str| path == "/home/u/.claude-use";
        assert_eq!(
            resolve_agent_shim_home(&env, "/home/u", &only_legacy),
            "/home/u/.claude-use"
        );
        let neither = |_: &str| false;
        assert_eq!(
            resolve_agent_shim_home(&env, "/home/u", &neither),
            "/home/u/.agent-shim"
        );
    }
}
