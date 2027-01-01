//! A file of the store that is there but blank, or holds `null`, is damaged: it is reported and never read as a file that is not there. Only what a launch reads for its cascade treats such a file as holding nothing.

use std::path::Path;

use agent_shim_core::config_parse::ParsedUrl;
use agent_shim_core::config_store::{ConfigFs, ConfigStoreError, MemoryConfigFs};
use agent_shim_core::launcher_core::identity::{
    LoadCascadeSourcesParams, load_cascade_sources, load_profile_source,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_core::stores::directory_rules::list_directory_rules;
use agent_shim_core::stores::identities::{identity_records, read_identity_by_id};
use agent_shim_core::stores::profiles::read_profile;
use agent_shim_core::stores::providers::{read_provider, read_provider_aliases};
use agent_shim_core::stores::route_overrides::{
    read_canonical_route_overrides, read_route_overrides, read_route_overrides_for_repair,
};
use agent_shim_core::stores::{patch_global_config, read_global_config};
use serde_json::json;

fn any_zone(_: &str) -> bool {
    true
}

fn any_url(_: &str) -> Option<ParsedUrl> {
    None
}

struct Store {
    fs: MemoryConfigFs,
    paths: LayoutPaths,
}

/// A store whose every file holds `text`.
fn store_of(text: &str) -> Store {
    let fs = MemoryConfigFs::new();
    let paths = LayoutPaths::build("/state");
    for file in [
        paths.global_config_file.clone(),
        paths.directory_rules_file.clone(),
        paths.route_overrides_file.clone(),
        paths.provider_aliases_file.clone(),
        format!("{}/p.json", paths.config_profiles_dir),
        format!("{}/z.json", paths.providers_dir),
        format!("{}/work/identity.json", paths.identities_dir),
        "/project/.agent-shim.json".to_owned(),
    ] {
        fs.write_utf8(Path::new(&file), text).expect("written");
    }
    Store { fs, paths }
}

#[test]
fn a_blank_or_null_file_of_the_store_is_damaged_and_not_missing() {
    for text in ["", " \n", "null"] {
        let Store { fs, paths } = store_of(text);
        let reads: [(&str, Result<(), ConfigStoreError>); 9] = [
            (
                "config.json",
                read_global_config(&fs, &paths, &any_zone).map(drop),
            ),
            (
                "directory rules",
                list_directory_rules(&fs, &paths).map(drop),
            ),
            (
                "route overrides",
                read_route_overrides(&fs, &paths).map(drop),
            ),
            (
                "route overrides as the door reads them",
                read_canonical_route_overrides(&fs, &paths).map(drop),
            ),
            (
                "route overrides for a removal",
                read_route_overrides_for_repair(&fs, &paths).map(drop),
            ),
            (
                "provider aliases",
                read_provider_aliases(&fs, &paths).map(drop),
            ),
            ("profile", read_profile(&fs, &paths, "p").map(drop)),
            (
                "provider",
                read_provider(&fs, &paths, "z", &any_url).map(drop),
            ),
            (
                "identity",
                read_identity_by_id(&fs, &paths, "work", &any_zone).map(drop),
            ),
        ];
        for (what, read) in reads {
            let error = read.expect_err(what);
            match text {
                "null" => assert!(
                    matches!(error, ConfigStoreError::Validation { .. }),
                    "{what}: {error}"
                ),
                _ => assert!(
                    matches!(error, ConfigStoreError::NotJson { .. }),
                    "{what}: {error}"
                ),
            }
        }
        let records = identity_records(&fs, &paths).expect("records");
        assert_eq!(records.len(), 1, "{text:?}");
        assert_eq!(records[0].id, "work");
        assert_eq!(records[0].name, None);
    }
}

#[test]
fn a_change_to_a_blank_file_is_refused_and_leaves_it_as_it_was() {
    let Store { fs, paths } = store_of("");
    let refused = patch_global_config(
        &fs,
        &paths,
        &[("defaultConfigProfile", Some(&json!("p")))],
        &any_zone,
        1,
        "t1",
    )
    .expect_err("refused");
    assert!(matches!(refused, ConfigStoreError::NotJson { .. }));
    assert_eq!(fs.read_raw(&paths.global_config_file).as_deref(), Some(""));
}

#[test]
fn a_launch_takes_a_blank_or_null_file_of_its_cascade_as_holding_nothing() {
    for text in ["", " \n", "null"] {
        let Store { fs, paths } = store_of(text);
        let loaded = load_cascade_sources(&LoadCascadeSourcesParams {
            fs: &fs,
            paths: &paths,
            home: "/home",
            cwd: "/project",
            is_time_zone: &any_zone,
            is_readable: &|_| true,
            base_config_profile: None,
            cli_override: None,
        })
        .expect("loaded");
        assert!(loaded.global_config.is_none());
        assert!(
            load_profile_source(&fs, &paths, "p")
                .expect("loaded")
                .is_none()
        );
    }
}
