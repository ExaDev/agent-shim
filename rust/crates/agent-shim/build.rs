//! Embeds the TypeScript executable the binary hands calls to, when a release build names one in `AGENT_SHIM_EMBED_DELEGATE`; any other build embeds nothing and says so at run time.

use std::path::PathBuf;

fn main() {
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
