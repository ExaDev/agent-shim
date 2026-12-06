//! Gives the binary the version the package is published under, read from the repository's `package.json`, and embeds the TypeScript executable the binary hands calls to when a release build names one in `AGENT_SHIM_EMBED_DELEGATE`; any other build embeds nothing and says so at run time.

use std::path::PathBuf;

/// The `version` the package manifest gives.
fn package_version(manifest: &std::path::Path) -> String {
    let text = std::fs::read_to_string(manifest)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", manifest.display()));
    text.split("\"version\"")
        .nth(1)
        .and_then(|rest| rest.split('"').nth(1))
        .unwrap_or_else(|| panic!("{} has no version", manifest.display()))
        .to_owned()
}

fn main() {
    let manifest = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"),
    )
    .join("../../../package.json");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!(
        "cargo:rustc-env=AGENT_SHIM_VERSION={}",
        package_version(&manifest)
    );
    println!("cargo:rerun-if-env-changed=AGENT_SHIM_EMBED_DELEGATE");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let target = out.join("delegate.bin");
    match std::env::var_os("AGENT_SHIM_EMBED_DELEGATE").filter(|path| !path.is_empty()) {
        Some(source) => {
            let source = PathBuf::from(source);
            println!("cargo:rerun-if-changed={}", source.display());
            std::fs::copy(&source, &target).unwrap_or_else(|error| {
                panic!("cannot embed {}: {error}", source.display());
            });
        }
        None => std::fs::write(&target, []).expect("an empty delegate file"),
    }
}
