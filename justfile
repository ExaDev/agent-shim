# Recipes over scripts/rust.sh, which is the one place cargo is run from, and the tasks of its xtask.

default:
    @just --list

# Checks formatting.
fmt:
    sh scripts/rust.sh fmt

# Lints, warnings denied.
clippy:
    sh scripts/rust.sh clippy

# Runs the tests against a throwaway agent-shim home.
test:
    home=$(mktemp -d); AGENT_SHIM_HOME="$home" sh scripts/rust.sh test; status=$?; rm -rf "$home"; exit $status

# The dependency allowlist and which crate may use what.
deny:
    sh scripts/rust.sh deny
    sh scripts/rust.sh deny-boundaries

# Writes the published schemas; `just schema --check` compares them instead.
schema *args:
    sh scripts/rust.sh xtask schema {{args}}

# Everything a change must pass.
check: fmt clippy test deny
    sh scripts/rust.sh xtask lint-config
    sh scripts/rust.sh xtask schema --check
    sh scripts/rust.sh xtask corpus scrub-check
    sh scripts/rust.sh xtask width-tables --check
    sh scripts/rust.sh xtask check-repo

# Builds the release binary.
build *args:
    sh scripts/rust.sh build -p agent-shim {{args}}

# Writes the npm packages of `version` to `out` from the binaries in `binaries`.
dist-npm version out binaries="rust/target/release":
    sh scripts/rust.sh xtask dist-npm --version "{{version}}" --binaries-dir "{{absolute_path(binaries)}}" --out "{{absolute_path(out)}}"

# Points this clone's git hooks and clean filter at xtask.
install-hooks:
    for hook in commit-msg pre-commit pre-push; do test -x ".githooks/$hook" || { echo "install-hooks: .githooks/$hook is missing, so the hooks in use are left as they are" >&2; exit 1; }; done
    git config core.hooksPath .githooks
    git config filter.secrets.clean "sh scripts/rust.sh xtask hook filter-clean %f"
    git config filter.secrets.smudge cat
    git config filter.secrets.required true

# Runs the Remote Control self-host lab against the agent-shim built here.
lab *args:
    sh scripts/rust.sh build -p agent-shim -p agent-shim-dev
    rust/target/release/agent-shim-dev rc-self-host-lab {{args}}

# Verifies the Claude Code versions the Remote Control verbs are recorded against.
verify-claude-code *args:
    sh scripts/rust.sh build -p agent-shim-dev
    rust/target/release/agent-shim-dev verify-claude-code {{args}}
