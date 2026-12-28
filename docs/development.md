# Development conventions

## Commands

Every build, lint and test goes through `scripts/rust.sh`, the one place cargo is run from. `just` has a recipe for each, and `just check` runs everything a change must pass.

| Recipe | What it runs |
| --- | --- |
| `just fmt`, `just clippy`, `just test` | formatting, lints with warnings denied, tests |
| `just deny` | the dependency allowlist and which crate may use what |
| `just schema` | writes `schema/*.schema.json` (`just schema --check` compares) |
| `just check` | all of the above, the lint configuration, the corpus scrub, the width tables and the repository rules |
| `just build` | the release binary, `target/release/agent-shim` |
| `just dist-npm <version> <out>` | the npm packages, from built binaries |
| `just lab`, `just verify-claude-code` | the Remote Control lab and the Claude Code version check |

## Test isolation

Never run a test or an experiment against a real `~/.agent-shim`, `~/.claude-use` or `~/.claude`. `just test` and the git hooks set `AGENT_SHIM_HOME` to a throwaway directory; do the same by hand, with a throwaway `HOME`, when trying a built binary.

## Git hooks

`just install-hooks` points the clone at `.githooks/` and sets the clean filter. Git stores both in `.git/config`, so a fresh clone must run it before committing. Each hook runs `xtask hook`:

- `commit-msg` requires a Conventional Commit message and refuses a `Claude-Session:` line.
- `pre-commit` refuses a merge commit on `main`, a squash merge and a mass deletion, and checks formatting and lints when Rust is staged.
- `pre-push` refuses a push that deletes many files, then runs the checks the pushed changes can break.

## Secret-redaction filter

`.gitattributes` routes text files through the `secrets` clean filter, `xtask hook filter-clean`, which redacts anything shaped like a credential before it reaches the object store. Without the filter configured, content is stored as it is, so run `just install-hooks` first. The filter refuses input that is not UTF-8.
