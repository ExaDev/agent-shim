#!/bin/sh
# The one place cargo is run from. Every other file in the repository (workflows, hooks, package scripts, other scripts) calls `sh scripts/rust.sh <check>` and never cargo itself, so there is one list of invocations to review, each against the committed lock file and the toolchain rust/rust-toolchain.toml pins, which applies because every check runs from rust/. scripts/check-cargo-entry.sh fails when anything else runs cargo directly; indirect forms such as sh -c or xargs are not detected.
#
# Usage: rust.sh <check> [arguments]. Checks:
#   fmt                         formatting
#   clippy                      lints, warnings denied
#   clippy-windows              the same lints for x86_64-pc-windows-gnu, which needs that target's C compiler (x86_64-w64-mingw32-gcc)
#   test [arguments]            the tests, narrowed by the arguments (a package, a filter)
#   build [arguments]           a release build with the lockfile as it is, of the packages named in the arguments
#   deny                        cargo-deny's bans, licences and sources, which change only with the change under review
#   deny-boundaries             cargo-deny's per-crate confinement (rust/deny-boundaries.toml)
#   advisories                  cargo-deny's advisories, which change with the advisory database
#   deny-bans <manifest> <config>        the bans check of another workspace with its own configuration (absolute paths)
#   deny-bans-json <manifest> <config>   the same, with cargo-deny's diagnostics as JSON lines on stderr
#   metadata [manifest]         the workspace members as cargo metadata JSON on stdout
#   xtask <task> [arguments]    a repository task: lint-config, corpus scrub-check, npm
#   install-wasm-bindgen        installs the wasm-bindgen command line tool at the version Cargo.lock pins, unless that version is already installed
set -eu

cd "$(dirname "$0")/../rust"

# The pinned toolchain is installed on first use, since rustup does not install it by itself. Its output goes to stderr so stdout stays clean for metadata.
rustup show active-toolchain >/dev/null 2>&1 || rustup toolchain install >&2

# Every check runs on the toolchain rust-toolchain.toml pins, whatever the host has set: a rustup directory override or a RUSTUP_TOOLCHAIN in the environment outranks the file, and a cargo earlier on PATH than rustup's (a package manager's) ignores it. The channel is read from the file, exported, and the directory of that toolchain's own cargo goes first on PATH.
channel=$(sed -n 's/^channel[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' rust-toolchain.toml)
[ -n "$channel" ] || { echo "rust.sh: no channel in rust/rust-toolchain.toml" >&2; exit 2; }
RUSTUP_TOOLCHAIN=$channel
export RUSTUP_TOOLCHAIN
PATH="$(dirname "$(rustup which cargo)"):${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
export PATH

# A check gives the same result on any host, so it takes nothing from the host's performance setup: no compiler wrapper (a cache such as sccache, set in the environment or in a cargo config, which is overridden here by empty values) and no build directory shared with other workspaces or other compiler versions, which can hold artefacts this compiler cannot read. Build output goes under rust/target, which is not tracked.
RUSTC_WRAPPER=
RUSTC_WORKSPACE_WRAPPER=
CARGO_BUILD_RUSTC_WRAPPER=
CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=
CARGO_TARGET_DIR=$PWD/target
CARGO_BUILD_BUILD_DIR=$PWD/target
export RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER CARGO_BUILD_RUSTC_WRAPPER CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER CARGO_TARGET_DIR CARGO_BUILD_BUILD_DIR
unset CARGO_BUILD_TARGET_DIR

check=${1:-}
[ "$#" -eq 0 ] || shift
case "$check" in
  fmt) cargo fmt --check ;;
  clippy) cargo clippy --locked --all-targets --all-features -- -D warnings ;;
  clippy-windows)
    rustup target add x86_64-pc-windows-gnu >&2
    cargo clippy --locked --all-targets --all-features --target x86_64-pc-windows-gnu -- -D warnings
    ;;
  test) cargo test --locked --all-targets --all-features "$@" ;;
  build) cargo build --locked --release "$@" ;;
  deny) cargo deny --locked check bans licenses sources ;;
  deny-boundaries) cargo deny --locked --config deny-boundaries.toml check bans ;;
  advisories) cargo deny --locked check advisories ;;
  deny-bans) cargo deny --locked --manifest-path "$1" --config "$2" check bans ;;
  deny-bans-json) cargo deny --locked --manifest-path "$1" --config "$2" --format json -L info check bans ;;
  metadata)
    if [ "$#" -gt 0 ]; then
      cargo metadata --locked --no-deps --format-version 1 --manifest-path "$1"
    else
      cargo metadata --locked --no-deps --format-version 1
    fi
    ;;
  # Replaces this shell, so a task started by git sees git as its parent, which the clean filter watches.
  xtask) exec cargo run --locked --quiet --package xtask -- "$@" ;;
  install-wasm-bindgen)
    version=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)
    [ -n "$version" ] || { echo "Cargo.lock does not pin wasm-bindgen" >&2; exit 1; }
    if [ "$(wasm-bindgen --version 2>/dev/null)" != "wasm-bindgen $version" ]; then
      cargo install --locked --version "$version" wasm-bindgen-cli
    fi
    ;;
  *)
    echo "usage: rust.sh fmt|clippy|clippy-windows|test|build|deny|deny-boundaries|advisories|deny-bans|deny-bans-json|metadata|xtask|install-wasm-bindgen [arguments]" >&2
    exit 2
    ;;
esac
