//! What `provider models` shows of a stored list and refuses to show, and what the provider commands print of a base URL holding a credential, run through the real binary.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_shim_core::launcher_core::catalogue::{
    catalogue_cache_path, catalogue_settings_fingerprint, catalogue_settings_path,
    catalogue_settings_text,
};
use agent_shim_core::paths::LayoutPaths;
use agent_shim_door::keepers::catalogue_credential_fingerprint;
use agent_shim_door::state::{
    FrontDoorState, RealDoorFs, write_front_door_codex_home, write_front_door_state,
};
use serde_json::{Value, json};

const GENERATION: &str = "10000000-0000-4000-8000-000000000001";
const SECRET_URL: &str = "http://user:hunter2@127.0.0.1:4000/v1?key=abc123";
const NAMED_URL: &str = "http://127.0.0.1:4000/v1";

struct World {
    root: PathBuf,
    paths: LayoutPaths,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl World {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let next = NEXT.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!("as-models-{}-{next}", std::process::id()));
        let paths = LayoutPaths::build(&root.join("state").to_string_lossy());
        for dir in [
            &paths.providers_dir,
            &paths.catalogue_dir,
            &paths.frontdoor_dir,
        ] {
            fs::create_dir_all(dir).expect("a directory");
        }
        let world = Self { root, paths };
        let login = r#"{"tokens":{"access_token":"account-token","account_id":"workspace"}}"#;
        world.write(&world.login(), login);
        world
    }

    fn write(&self, file: &Path, text: &str) {
        fs::create_dir_all(file.parent().expect("a parent")).expect("a directory");
        fs::write(file, text).expect("a file");
    }

    fn login(&self) -> PathBuf {
        self.root.join("codex/auth.json")
    }

    fn define(&self, name: &str, provider: &Value) {
        let file = Path::new(&self.paths.providers_dir).join(format!("{name}.json"));
        self.write(&file, &provider.to_string());
    }

    fn list_file(&self, name: &str) -> PathBuf {
        PathBuf::from(catalogue_cache_path(&self.paths.catalogue_dir, name, None))
    }

    fn digest_file(&self, name: &str) -> PathBuf {
        PathBuf::from(catalogue_settings_path(&self.paths.catalogue_dir, name))
    }

    /// Stores a list of the HTTP provider `name`, as one fetched under `provider`.
    fn store(&self, name: &str, provider: &Value) {
        let list = json!({ "fetchedAt": 1, "url": SECRET_URL, "models": [{ "id": format!("{name}-served") }] });
        self.write(&self.list_file(name), &list.to_string());
        let digest = catalogue_settings_text(&catalogue_settings_fingerprint(provider), 1.0);
        self.write(&self.digest_file(name), &digest);
    }

    /// Stores a Codex list naming `account` and `supervisor`, at `file`.
    fn store_codex(&self, file: &Path, account: Option<&str>, supervisor: Option<u32>) {
        let mut list =
            json!({ "fetchedAt": 1, "url": SECRET_URL, "models": [{ "id": "gpt-test" }] });
        if let Some(account) = account {
            list["credentialFingerprint"] = json!(account);
        }
        if let Some(supervisor) = supervisor {
            list["supervisorPid"] = json!(supervisor);
        }
        self.write(file, &list.to_string());
    }

    /// Records this process as the serving door, whose Codex login is under `home`.
    fn serve(&self, home: &Path) -> PathBuf {
        let pid = std::process::id();
        let state = FrontDoorState {
            supervisor_pid: Some(pid),
            port: Some(1234),
            ..FrontDoorState::default()
        };
        write_front_door_state(
            &RealDoorFs,
            Path::new(&self.paths.frontdoor_state_file),
            &state,
        )
        .expect("a state");
        write_front_door_codex_home(
            &RealDoorFs,
            Path::new(&self.paths.frontdoor_dir),
            pid,
            &home.to_string_lossy(),
            GENERATION,
        )
        .expect("a door record");
        let file = catalogue_cache_path(&self.paths.catalogue_dir, "c", Some((pid, GENERATION)));
        PathBuf::from(file)
    }

    fn command(&self, args: &[&str], codex_home: &Path) -> Result<String, String> {
        let output = Command::new(env!("CARGO_BIN_EXE_agent-shim"))
            .arg("provider")
            .args(args)
            .env_clear()
            .env("HOME", &self.root)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("AGENT_SHIM_HOME", self.root.join("state"))
            .env("CODEX_HOME", codex_home)
            .output()
            .expect("the binary runs");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        if output.status.success() {
            Ok(text(&output.stdout))
        } else {
            Err(text(&output.stderr))
        }
    }

    fn run(&self, args: &[&str]) -> Result<String, String> {
        self.command(args, &self.root.join("codex"))
    }

    fn refused(&self, args: &[&str]) -> String {
        let refusal = self.run(args).expect_err("a refusal");
        let root = self.root.to_string_lossy();
        assert!(!refusal.contains(&*root), "a path is shown: {refusal}");
        refusal
    }
}

fn http(base_url: &str) -> Value {
    json!({ "displayName": "H", "baseUrl": base_url, "credential": { "sources": [{ "literal": "unused" }] }, "catalogue": { "tier": "sonnet" } })
}

fn codex() -> Value {
    json!({ "kind": "codex", "displayName": "C", "credential": { "sources": [{ "literal": "unused" }] } })
}

fn account() -> String {
    catalogue_credential_fingerprint(true, "account-token", Some("workspace"))
}

fn holds_no_credential(output: &str) {
    assert!(!output.contains("hunter2"), "{output}");
    assert!(!output.contains("abc123"), "{output}");
}

fn names_the_url_alone(output: &str) {
    assert!(output.contains(NAMED_URL), "{output}");
    holds_no_credential(output);
}

/// Makes `file` unreadable the way `code` names. False where this process can read it all the same.
fn break_file(file: &Path, code: &str) -> bool {
    if code == "EACCES" {
        fs::set_permissions(file, fs::Permissions::from_mode(0o000)).expect("a mode");
        return fs::read(file).is_err();
    }
    fs::remove_file(file).expect("removed");
    if code == "EISDIR" {
        fs::create_dir(file).expect("a directory");
    } else {
        symlink(file, file).expect("a link");
    }
    true
}

const FAULTS: [&str; 3] = ["EACCES", "EISDIR", "ELOOP"];

#[test]
fn a_stored_list_that_cannot_be_read_is_named_by_its_fault_for_that_provider_only() {
    for code in FAULTS {
        for digest in [false, true] {
            let world = World::new();
            let provider = http("https://example.test");
            for name in ["bad", "good"] {
                world.define(name, &provider);
                world.store(name, &provider);
            }
            let file = if digest {
                world.digest_file("bad")
            } else {
                world.list_file("bad")
            };
            if !break_file(&file, code) {
                continue;
            }
            let good = world.run(&["models", "good"]).expect("a list");
            assert!(good.contains("good-served"));
            let refusal = world.refused(&["models", "bad"]);
            assert!(refusal.contains("\"bad\""), "{refusal}");
            assert!(refusal.contains(&format!("({code})")), "{refusal}");
        }
    }
}

#[test]
fn a_codex_login_or_list_that_cannot_be_read_is_named_by_its_fault() {
    for code in FAULTS {
        for login in [true, false] {
            let world = World::new();
            world.define("c", &codex());
            let list = world.list_file("c");
            world.store_codex(&list, Some(&account()), None);
            let file = if login { world.login() } else { list };
            if !break_file(&file, code) {
                continue;
            }
            let refusal = world.refused(&["models", "c"]);
            let named = if login {
                format!("The login of the Codex provider \"c\" cannot be read ({code})")
            } else {
                format!("The stored catalogue of \"c\" cannot be read ({code})")
            };
            assert!(refusal.contains(&named), "{refusal}");
        }
    }
    let world = World::new();
    world.define("c", &codex());
    world.store_codex(&world.list_file("c"), Some(&account()), None);
    world.write(&world.login(), "not json");
    let refusal = world.refused(&["models", "c"]);
    assert_eq!(refusal.trim(), "agent-shim: invalid Codex login file");
}

#[test]
fn a_codex_list_is_shown_only_for_the_account_and_the_door_it_was_fetched_for() {
    let world = World::new();
    world.define("c", &codex());
    world.store_codex(&world.list_file("c"), Some(&account()), None);
    for args in [&["models", "c"][..], &["models", "c", "--json"]] {
        names_the_url_alone(&world.run(args).expect("a list"));
    }
    let shown = world.run(&["models", "c", "--json"]).expect("a list");
    let shown: Value = serde_json::from_str(&shown).expect("json");
    assert_eq!(shown["listed"], json!(["gpt-test"]));
    for other in [Some("other-account"), None] {
        world.store_codex(&world.list_file("c"), other, None);
        let refusal = world.refused(&["models", "c"]);
        assert!(refusal.contains("different Codex account"), "{refusal}");
    }

    // The serving door's own list, read with the login of the door and not of the caller.
    let list = world.serve(&world.root.join("codex"));
    world.store_codex(&list, Some(&account()), Some(std::process::id()));
    let elsewhere = world.root.join("elsewhere");
    let shown = world.command(&["models", "c"], &elsewhere);
    assert!(shown.expect("a list").contains("gpt-test"));
    for owner in [Some(std::process::id() + 1), None] {
        world.store_codex(&list, Some(&account()), owner);
        let refusal = world.refused(&["models", "c"]);
        assert!(refusal.contains("different front door"), "{refusal}");
    }
}

/// A login that is missing or damaged is refused by its file, before anything is fetched, which tells whose home a refresh reads.
#[test]
fn a_refresh_reads_the_login_of_the_serving_door_and_the_callers_when_none_serves() {
    let world = World::new();
    world.define("c", &codex());
    let binary = world.root.join("bin/codex");
    world.write(&binary, "#!/bin/sh\necho codex-cli 0.150.0\n");
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("a command");
    let (damaged, empty) = (world.root.join("damaged"), world.root.join("empty"));
    world.write(&damaged.join("auth.json"), "not json");
    let refresh = |home: &Path| {
        let refusal = world.command(&["models", "c", "--refresh"], home);
        refusal.expect_err("a refusal")
    };
    let (of_damaged, of_empty) = (refresh(&damaged), refresh(&empty));
    assert!(of_damaged.contains("damaged/auth.json"), "{of_damaged}");
    assert!(of_empty.contains("empty/auth.json"), "{of_empty}");
    world.serve(&damaged);
    assert_eq!(refresh(&empty), of_damaged);
    world.serve(&empty);
    assert_eq!(refresh(&damaged), of_empty);
    // A recorded door whose process is gone serves nothing.
    let gone = FrontDoorState {
        supervisor_pid: Some(i32::MAX.unsigned_abs()),
        port: Some(1234),
        ..FrontDoorState::default()
    };
    let file = Path::new(&world.paths.frontdoor_state_file);
    write_front_door_state(&RealDoorFs, file, &gone).expect("a state");
    assert_eq!(refresh(&damaged), of_damaged);
}

#[test]
fn a_list_fetched_under_other_settings_is_not_shown() {
    let world = World::new();
    world.define("h", &http("https://new.example"));
    world.store("h", &http("https://old.example"));
    let refusal = world.refused(&["models", "h"]);
    let other = "fetched under a base URL, catalogue URL or credential other than the provider's current ones";
    assert!(refusal.contains(other), "{refusal}");
    fs::remove_file(world.digest_file("h")).expect("removed");
    let refusal = world.refused(&["models", "h"]);
    let unknown = "has no record of the settings it was fetched under";
    assert!(refusal.contains(unknown), "{refusal}");
    world.store("h", &http("https://new.example"));
    for args in [&["models", "h"][..], &["models", "h", "--json"]] {
        let shown = world.run(args).expect("a list");
        assert!(shown.contains("h-served"));
        names_the_url_alone(&shown);
    }
}

#[test]
fn a_base_url_is_named_without_its_credential_wherever_it_is_printed() {
    let world = World::new();
    let add = |name: &str, credential: &str, json: bool| {
        let mut args = vec![
            "add",
            name,
            "--display-name",
            "Local",
            "--base-url",
            SECRET_URL,
        ];
        args.extend(["--credential", credential]);
        args.extend(json.then_some("--json"));
        world.run(&args).expect("added")
    };
    names_the_url_alone(&add("local", "literal:dummy", false));
    let set = ["set", "local", "--display-name", "Renamed"];
    names_the_url_alone(&world.run(&set).expect("set"));
    for args in [&["list"][..], &["list", "--json"], &["show", "local"]] {
        names_the_url_alone(&world.run(args).expect("shown"));
    }
    // `show --json` prints the file's own fields, so that its value can be stored again.
    let whole = world.run(&["show", "local", "--json"]).expect("shown");
    let whole: Value = serde_json::from_str(&whole).expect("json");
    assert_eq!(whole["baseUrl"], SECRET_URL);

    let added: Value = serde_json::from_str(&add("json", "literal:dummy", true)).expect("json");
    assert_eq!(
        (&added["action"], &added["value"]["baseUrl"]),
        (&json!("created"), &json!(NAMED_URL))
    );

    for (kind, credential) in [
        ("literal", "literal:TOPSECRETVALUE"),
        ("command", "command:vault read --token TOPSECRETVALUE"),
        ("env", "env:SOME_TOKEN"),
        ("file", "file:/run/secrets/token"),
        ("op", "op:op://vault/item/field"),
        ("keychain", "keychain:service:account"),
    ] {
        let name = format!("p-{kind}");
        let renamed = format!("{name}-renamed");
        let outputs = [
            add(&name, credential, true),
            (world.run(&["set", &name, "--display-name", "R", "--json"])).expect("set"),
            (world.run(&["rename", &name, &renamed, "--json"])).expect("renamed"),
        ];
        for output in &outputs {
            assert!(!output.contains("TOPSECRETVALUE"), "{kind}: {output}");
            holds_no_credential(output);
        }
        let first: Value = serde_json::from_str(&outputs[0]).expect("json");
        assert_eq!(first["value"]["credential"]["sources"][0]["kind"], kind);
    }
}

#[test]
fn a_base_url_nothing_dials_is_refused_and_changes_nothing() {
    let world = World::new();
    let add = |name: &str, url: &str| {
        let args = ["add", name, "--display-name", "N", "--base-url", url];
        world.run(&[&args[..], &["--credential", "literal:x"]].concat())
    };
    let refusal = add("ftpp", "ftp://example.com/").expect_err("a refusal");
    assert!(
        refusal.contains("must be an http or https URL, not ftp"),
        "{refusal}"
    );
    let refusal = add("zero", "http://localhost:0/").expect_err("a refusal");
    assert!(refusal.contains("must not name port 0"), "{refusal}");
    add("fine", "http://localhost:4000/").expect("added");
    let set = ["set", "fine", "--base-url", "http://localhost:0/"];
    let refusal = world.run(&set).expect_err("a refusal");
    assert!(refusal.contains("must not name port 0"), "{refusal}");
    let kept = world.run(&["show", "fine", "--json"]).expect("shown");
    assert!(kept.contains("http://localhost:4000/"), "{kept}");
    world.refused(&["show", "zero"]);
}
