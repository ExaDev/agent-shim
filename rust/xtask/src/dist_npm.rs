//! `dist-npm`: writes the npm packages of a release from built binaries, so no JavaScript or `package.json` is committed. One package per platform holds the native binary; each wrapper package depends on all of them at the exact version and runs the one for the machine it is on.
//!
//! `--binaries-dir` is either a directory of the six release artefacts, all of which must be there, or a build directory holding only `agent-shim`, which is packaged for the platform this runs on.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value, json};

use crate::error::TaskError;
use crate::git;

/// A platform as npm names it, and the release artefact built for it.
struct Platform {
    os: &'static str,
    cpu: &'static str,
    artefact: &'static str,
}

const PLATFORMS: [Platform; 6] = [
    Platform {
        os: "darwin",
        cpu: "arm64",
        artefact: "agent-shim-macos-arm64",
    },
    Platform {
        os: "darwin",
        cpu: "x64",
        artefact: "agent-shim-macos-x64",
    },
    Platform {
        os: "linux",
        cpu: "x64",
        artefact: "agent-shim-linux-x64",
    },
    Platform {
        os: "linux",
        cpu: "arm64",
        artefact: "agent-shim-linux-arm64",
    },
    Platform {
        os: "win32",
        cpu: "x64",
        artefact: "agent-shim-windows-x64.exe",
    },
    Platform {
        os: "win32",
        cpu: "arm64",
        artefact: "agent-shim-windows-arm64.exe",
    },
];

impl Platform {
    fn name(&self) -> String {
        format!("{}-{}", self.os, self.cpu)
    }

    fn package(&self) -> String {
        format!("@exadev/agent-shim-{}", self.name())
    }

    fn binary(&self) -> &'static str {
        if self.os == "win32" {
            "agent-shim.exe"
        } else {
            "agent-shim"
        }
    }
}

/// A wrapper package: its name, and the registry it is published to when that is not npm's.
struct Wrapper {
    name: &'static str,
    registry: Option<&'static str>,
}

const GITHUB_PACKAGES: &str = "https://npm.pkg.github.com";

/// The project's name and its former one, on npm, and both again scoped on GitHub Packages.
const WRAPPERS: [Wrapper; 4] = [
    Wrapper {
        name: "agent-shim",
        registry: None,
    },
    Wrapper {
        name: "claude-use",
        registry: None,
    },
    Wrapper {
        name: "@exadev/agent-shim",
        registry: Some(GITHUB_PACKAGES),
    },
    Wrapper {
        name: "@exadev/claude-use",
        registry: Some(GITHUB_PACKAGES),
    },
];

/// The command names every wrapper installs.
const COMMANDS: [&str; 2] = ["agent-shim", "claude-use"];

/// The least Node that runs the launcher: `execFileSync` and `require.resolve` as it uses them.
const NODE_ENGINE: &str = ">=18";

const DESCRIPTION: &str = "A profile manager and launcher for Claude Code that lets one person run multiple logins from one machine while controlling what gets shared between them.";
const REPOSITORY: &str = "https://github.com/ExaDev/agent-shim";

/// The script npm installs as the command: it runs the platform package's binary with the same arguments and ends as it ends. A terminal sends Ctrl-C to both processes, so the script ignores it and leaves the answer to the binary.
const LAUNCHER: &str = r#"#!/usr/bin/env node
"use strict";

const { execFileSync } = require("node:child_process");

const platform = `${process.platform}-${process.arch}`;
const file = process.platform === "win32" ? "agent-shim.exe" : "agent-shim";
let binary;
try {
  binary = require.resolve(`@exadev/agent-shim-${platform}/bin/${file}`);
} catch {
  process.stderr.write(`agent-shim: the package @exadev/agent-shim-${platform} is not installed. Reinstall without --no-optional or --omit=optional.\n`);
  process.exit(1);
}

process.on("SIGINT", () => {});
process.on("SIGQUIT", () => {});
try {
  execFileSync(binary, process.argv.slice(2), { stdio: "inherit" });
} catch (error) {
  if (error.signal) {
    process.removeAllListeners(error.signal);
    process.kill(process.pid, error.signal);
  } else if (typeof error.status === "number") {
    process.exit(error.status);
  } else {
    throw error;
  }
}
"#;

/// What `dist-npm` was asked for.
#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub version: String,
    pub binaries: PathBuf,
    pub out: PathBuf,
    /// Also make each package's tarball with `npm pack`.
    pub pack: bool,
}

/// The options of the command line, or None when it is not one `dist-npm` accepts.
pub fn options(arguments: &[&str]) -> Option<Options> {
    let (mut version, mut binaries, mut out, mut pack) = (None, None, None, false);
    let mut rest = arguments.iter();
    while let Some(&flag) = rest.next() {
        match flag {
            "--pack" => pack = true,
            "--version" => version = Some((*rest.next()?).to_owned()),
            "--binaries-dir" => binaries = Some(PathBuf::from(rest.next()?)),
            "--out" => out = Some(PathBuf::from(rest.next()?)),
            _ => return None,
        }
    }
    Some(Options {
        version: version?,
        binaries: binaries?,
        out: out?,
        pack,
    })
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> TaskError {
    let path = path.to_path_buf();
    move |source| TaskError::Io { path, source }
}

/// The platforms to package and the binary of each.
fn binaries(directory: &Path) -> Result<Vec<(&'static Platform, PathBuf)>, TaskError> {
    let present = |platform: &Platform| directory.join(platform.artefact).is_file();
    if PLATFORMS.iter().any(present) {
        let missing: Vec<&str> = PLATFORMS
            .iter()
            .filter(|platform| !present(platform))
            .map(|platform| platform.artefact)
            .collect();
        if !missing.is_empty() {
            return Err(TaskError::Build(format!(
                "{} is missing {}",
                directory.display(),
                missing.join(", ")
            )));
        }
        return Ok(PLATFORMS
            .iter()
            .map(|platform| (platform, directory.join(platform.artefact)))
            .collect());
    }
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let cpu = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    let host = PLATFORMS
        .iter()
        .find(|platform| platform.os == os && platform.cpu == cpu)
        .ok_or_else(|| TaskError::Build(format!("no package is made for {os}-{cpu}")))?;
    let binary = directory.join(host.binary());
    if !binary.is_file() {
        return Err(TaskError::Build(format!(
            "{} holds neither the release artefacts nor {}",
            directory.display(),
            host.binary()
        )));
    }
    Ok(vec![(host, binary)])
}

/// The fields every package shares.
fn metadata(name: &str, version: &str) -> Map<String, Value> {
    let mut package = Map::new();
    package.insert("name".to_owned(), json!(name));
    package.insert("version".to_owned(), json!(version));
    package.insert("description".to_owned(), json!(DESCRIPTION));
    package.insert("license".to_owned(), json!("MIT"));
    package.insert(
        "repository".to_owned(),
        json!({ "type": "git", "url": format!("git+{REPOSITORY}.git") }),
    );
    package.insert("homepage".to_owned(), json!(format!("{REPOSITORY}#readme")));
    package.insert("bugs".to_owned(), json!(format!("{REPOSITORY}/issues")));
    package
}

fn platform_package(platform: &Platform, version: &str) -> Value {
    let mut package = metadata(&platform.package(), version);
    package.insert("os".to_owned(), json!([platform.os]));
    package.insert("cpu".to_owned(), json!([platform.cpu]));
    // A name of its own, so installing a platform package beside a wrapper does not fight over the command. npm also makes the file executable for it.
    let mut bin = Map::new();
    bin.insert(
        format!("agent-shim-{}", platform.name()),
        json!(format!("bin/{}", platform.binary())),
    );
    package.insert("bin".to_owned(), Value::Object(bin));
    package.insert("publishConfig".to_owned(), json!({ "access": "public" }));
    Value::Object(package)
}

fn wrapper_package(wrapper: &Wrapper, version: &str) -> Value {
    let mut package = metadata(wrapper.name, version);
    package.insert("engines".to_owned(), json!({ "node": NODE_ENGINE }));
    let bin: Map<String, Value> = COMMANDS
        .iter()
        .map(|command| ((*command).to_owned(), json!("bin/agent-shim.cjs")))
        .collect();
    package.insert("bin".to_owned(), Value::Object(bin));
    let dependencies: Map<String, Value> = PLATFORMS
        .iter()
        .map(|platform| (platform.package(), json!(version)))
        .collect();
    package.insert(
        "optionalDependencies".to_owned(),
        Value::Object(dependencies),
    );
    let mut publish = Map::new();
    publish.insert("access".to_owned(), json!("public"));
    if let Some(registry) = wrapper.registry {
        publish.insert("registry".to_owned(), json!(registry));
    }
    package.insert("publishConfig".to_owned(), Value::Object(publish));
    Value::Object(package)
}

/// The directory a package is written to under `--out`.
fn directory_name(package: &str) -> String {
    package.trim_start_matches('@').replace('/', "-")
}

fn write_package(directory: &Path, package: &Value) -> Result<(), TaskError> {
    std::fs::create_dir_all(directory.join("bin")).map_err(io(directory))?;
    let manifest = directory.join("package.json");
    let text = serde_json::to_string_pretty(package).map_err(|source| TaskError::Json {
        what: manifest.display().to_string(),
        detail: source.to_string(),
    })?;
    std::fs::write(&manifest, format!("{text}\n")).map_err(io(&manifest))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), TaskError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).map_err(io(path))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), TaskError> {
    Ok(())
}

/// Writes every package under `options.out`, which must be empty or absent, and returns their directories.
fn generate(options: &Options, root: &Path) -> Result<Vec<PathBuf>, TaskError> {
    let found = binaries(&options.binaries)?;
    let out = &options.out;
    if out.exists() && std::fs::read_dir(out).map_err(io(out))?.next().is_some() {
        return Err(TaskError::Build(format!("{} is not empty", out.display())));
    }
    let copy = |from: &Path, to: &Path| std::fs::copy(from, to).map(|_| ()).map_err(io(from));
    let licence = root.join("LICENSE");
    let mut written = Vec::new();
    for (platform, binary) in found {
        let directory = out.join(directory_name(&platform.package()));
        write_package(&directory, &platform_package(platform, &options.version))?;
        let target = directory.join("bin").join(platform.binary());
        copy(&binary, &target)?;
        make_executable(&target)?;
        copy(&licence, &directory.join("LICENSE"))?;
        written.push(directory);
    }
    for wrapper in &WRAPPERS {
        let directory = out.join(directory_name(wrapper.name));
        write_package(&directory, &wrapper_package(wrapper, &options.version))?;
        let launcher = directory.join("bin/agent-shim.cjs");
        std::fs::write(&launcher, LAUNCHER).map_err(io(&launcher))?;
        make_executable(&launcher)?;
        copy(&licence, &directory.join("LICENSE"))?;
        copy(&root.join("README.md"), &directory.join("README.md"))?;
        written.push(directory);
    }
    Ok(written)
}

pub fn run(options: &Options) -> Result<Vec<String>, TaskError> {
    let written = generate(options, &git::root()?)?;
    for directory in &written {
        println!("dist-npm: {}", directory.display());
        if options.pack {
            let destination = std::path::absolute(&options.out).map_err(io(&options.out))?;
            let status = Command::new("npm")
                .args(["pack", "--pack-destination"])
                .arg(&destination)
                .current_dir(directory)
                .status()
                .map_err(io(Path::new("npm")))?;
            if !status.success() {
                return Ok(vec![format!(
                    "dist-npm: npm pack failed in {}",
                    directory.display()
                )]);
            }
        }
    }
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::Scratch;

    fn scratch_with(files: &[&str]) -> Scratch {
        let scratch = Scratch::new("dist");
        scratch.write("root/LICENSE", "licence");
        scratch.write("root/README.md", "readme");
        for file in files {
            scratch.write(&format!("binaries/{file}"), "binary");
        }
        scratch
    }

    fn asked(scratch: &Scratch) -> Options {
        Options {
            version: "19.0.0".to_owned(),
            binaries: scratch.0.join("binaries"),
            out: scratch.0.join("out"),
            pack: false,
        }
    }

    fn manifest(scratch: &Scratch, directory: &str) -> Value {
        let text =
            std::fs::read_to_string(scratch.0.join("out").join(directory).join("package.json"));
        serde_json::from_str(&text.unwrap()).unwrap()
    }

    #[test]
    fn six_artefacts_make_six_platform_packages_and_four_wrappers() {
        let artefacts: Vec<&str> = PLATFORMS.iter().map(|platform| platform.artefact).collect();
        let scratch = scratch_with(&artefacts);
        let written = generate(&asked(&scratch), &scratch.0.join("root")).unwrap();
        assert_eq!(written.len(), 10);
        let platform = manifest(&scratch, "exadev-agent-shim-win32-arm64");
        assert_eq!(platform["name"], "@exadev/agent-shim-win32-arm64");
        assert_eq!(platform["os"], json!(["win32"]));
        assert_eq!(platform["cpu"], json!(["arm64"]));
        assert!(
            scratch
                .0
                .join("out/exadev-agent-shim-win32-arm64/bin/agent-shim.exe")
                .is_file()
        );
        for wrapper in &WRAPPERS {
            let package = manifest(&scratch, &directory_name(wrapper.name));
            assert_eq!(package["name"], wrapper.name);
            assert_eq!(package["bin"]["agent-shim"], "bin/agent-shim.cjs");
            assert_eq!(package["bin"]["claude-use"], "bin/agent-shim.cjs");
            let dependencies = package["optionalDependencies"].as_object().unwrap();
            assert_eq!(dependencies.len(), 6);
            assert!(dependencies.values().all(|version| version == "19.0.0"));
        }
        assert_eq!(
            manifest(&scratch, "exadev-claude-use")["publishConfig"]["registry"],
            GITHUB_PACKAGES
        );
    }

    #[test]
    fn a_missing_artefact_stops_the_release() {
        let scratch = scratch_with(&["agent-shim-linux-x64"]);
        let refused = generate(&asked(&scratch), &scratch.0.join("root")).unwrap_err();
        assert!(refused.to_string().contains("agent-shim-macos-arm64"));
    }

    #[test]
    fn a_build_directory_makes_the_package_of_this_platform_only() {
        let name = if cfg!(windows) {
            "agent-shim.exe"
        } else {
            "agent-shim"
        };
        let scratch = scratch_with(&[name]);
        let written = generate(&asked(&scratch), &scratch.0.join("root")).unwrap();
        assert_eq!(written.len(), 1 + WRAPPERS.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let binary = written[0].join("bin/agent-shim");
            assert_eq!(
                std::fs::metadata(binary).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
    }

    #[test]
    fn a_full_output_directory_is_left_alone() {
        let scratch = scratch_with(&["agent-shim", "agent-shim.exe"]);
        scratch.write("out/kept", "x");
        assert!(generate(&asked(&scratch), &scratch.0.join("root")).is_err());
    }

    #[test]
    fn the_command_line_needs_all_three_places() {
        let words = ["--version", "1.0.0", "--binaries-dir", "b", "--out", "o"];
        assert_eq!(options(&words).map(|options| options.pack), Some(false));
        assert_eq!(options(&words[..4]), None);
        assert_eq!(options(&["--surprise"]), None);
    }
}
