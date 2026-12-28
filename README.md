# agent-shim

[![GitHub](https://img.shields.io/badge/GitHub-181717?logo=github&logoColor=white)](https://github.com/ExaDev/agent-shim) [![npm](https://img.shields.io/badge/npm-CB3837?logo=npm&logoColor=white)](https://www.npmjs.com/package/agent-shim) [![Release](https://img.shields.io/github/v/release/ExaDev/agent-shim)](https://github.com/ExaDev/agent-shim/releases/latest) [![CI](https://img.shields.io/github/actions/workflow/status/ExaDev/agent-shim/ci.yml?branch=main)](https://github.com/ExaDev/agent-shim/actions) [![Homebrew](https://img.shields.io/badge/Homebrew-FBB040?logo=homebrew&logoColor=white)](https://github.com/ExaDev/homebrew-agent-shim) [![Scoop](https://img.shields.io/badge/Scoop-205081?logo=data:image/svg%2Bxml%3Bbase64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCI+PHBhdGggZD0iTTExIDJoMnY5aC0yek0xMiAyMmE3IDcgMCAwIDAgNy03SDVhNyA3IDAgMCAwIDcgN3oiIGZpbGw9IiNmZmYiLz48L3N2Zz4K&logoColor=white)](https://github.com/ExaDev/scoop-agent-shim)

A profile manager and launcher for [Claude Code](https://claude.com/claude-code) and [Codex CLI](https://developers.openai.com/codex/cli/) that lets one person run multiple logins from one machine while controlling — precisely, and per working directory — what gets shared between them.

[![npm downloads chart, log scale](https://shieldcn.dev/chart/npm/agent-shim.svg?bg=transparent&logo=false&yScale=log)](https://www.npmjs.com/package/agent-shim)

## The problem

Claude Code keeps everything it knows in one place: `~/.claude`. Skills, memory, conventions, but also every conversation transcript, session file, and task list you've ever produced, across every project you've ever touched. If you want a second login (a personal account alongside a work one, say) or you want to keep one client's work cleanly separated from another's, there's no built-in way to say "share the skills and conventions, but not the history" — it's all one directory, all or nothing.

`agent-shim` solves this with two independent things:

- **An identity** is a login. It's the thing that owns credentials and daemon state, and it's what you switch between with `claude @work` or `claude @personal`.
- **A configuration profile** is a reusable, named bundle of sharing rules — what's visible, what isn't. It exists independently of any identity, and which one applies can depend entirely on which directory you're working in.

Keeping these separate matters because they answer different questions. "Which login am I using?" and "What should this login see right now?" don't have to have the same answer every time, and forcing them to share one concept (as most ad hoc setups do) means you can't express "one login, several different sharing postures depending on where I am" — which turns out to be the common case.

## Prerequisites

[Claude Code](https://claude.com/claude-code) (agent-shim launches it rather than bundling it), and for Codex identities the [Codex CLI](https://developers.openai.com/codex/cli/). The install script needs macOS or Linux with `curl`; building from source needs `rustup`.

## Install

```bash
curl -fsSL https://github.com/ExaDev/agent-shim/releases/latest/download/install.sh | sh
```

This installs `agent-shim` alone into `~/.local/bin`; your existing `claude` command is left untouched. Add `~/.local/bin` to `PATH` if a shell's default doesn't already include it (`export PATH="$HOME/.local/bin:$PATH"`), since the commands below run `agent-shim` by bare name. `agent-shim run [args...]` reaches the same identity-resolve, farm-resync, spawn pipeline a `claude`-named binary would, so every feature already works with no further setup. Run `agent-shim shim enable` once for the shorter `claude @<name>` form (`shim disable` reverses it).

Also available: npm (`npm install -g agent-shim`), Homebrew (`brew install ExaDev/agent-shim/agent-shim`), Scoop on Windows and GitHub Packages. Each channel's commands and the platform support matrix are in [docs/installation.md](docs/installation.md).

## Renamed from claude-use

agent-shim was called `claude-use` until it was renamed. Everything written for the old name keeps working, and `agent-shim doctor` lists what still uses it:

- The `claude-use` command is installed beside `agent-shim` by every channel and runs the same program.
- `CLAUDE_USE_*` environment variables are read wherever `AGENT_SHIM_*` is; the current name wins when both are set.
- An existing `~/.claude-use` is used in place when there is no `~/.agent-shim`. Do not move it: macOS Claude Code keys each identity's Keychain login on the exact path of its configuration directory (`<root>/identities/<id>`), so relocating the root signs every identity out. A fresh installation uses `~/.agent-shim`.
- A committed `.claude-use.json` or `.claude-use.local.json` is read when the directory has no `.agent-shim.json` or `.agent-shim.local.json`; `configure` keeps writing into the legacy local file while it is the only one.
- A farm manifest written under the old name is read, and replaced by the current one on the next resync.
- A session launched by a release under the old name keeps working against a newer front door: its internal `x-claude-use-*` request headers are accepted as their `x-agent-shim-*` equivalents and never forwarded upstream.
- npm: `claude-use` is still published, identical to `agent-shim` and exposing both commands, so `npm install -g claude-use` keeps tracking releases. Homebrew moves an installed `claude-use` formula to `agent-shim` on upgrade.

## Quick start

```bash
agent-shim identity add personal      # create your first identity (a fresh login)
agent-shim run @personal              # log in and start using it
```

That's it — with no further configuration, everything in `~/.claude` that isn't credentials or daemon runtime is classified into categories (see below) and shared according to sensible defaults. Add a second identity, add configuration profiles, and add directory rules only once you actually need more control than that.

## Codex CLI

Create a separate Codex identity and launch the installed Codex CLI:

```sh
agent-shim identity add codex-work --agent codex
agent-shim run --agent codex @codex-work login
agent-shim run --agent codex @codex-work
```

Each Codex identity gets its own `CODEX_HOME`, credentials and databases, with Codex-specific sharing rules over `~/.codex`. Native flags and subcommands are forwarded to Codex. See [docs/codex-cli.md](docs/codex-cli.md) for selection, sharing, configuration and supported integrations.

## Concepts

`agent-shim` separates two things most ad hoc multi-account setups conflate:

- **An identity** is a login: the thing that owns credentials and daemon state, selected with `agent-shim run @<name>` or, once `agent-shim shim enable` has run, `claude @<name>`. Its name is the `name` in its `identity.json`; its directory is named by an id fixed when it is created, so `identity rename` changes the name and every reference to it without moving the directory, the login or the usage, while sessions keep running on it. See [docs/configuration-model.md](docs/configuration-model.md#identities).
- **A configuration profile** is a reusable, named bundle of sharing rules, independent of any identity, resolved per working directory via directory rules or a committed `.agent-shim.json`.

A third, optional thing sits on top of identities: **a pool** is a named list of them. Select `pool:<name>` where an identity name goes (`claude @pool:subs`) and agent-shim picks the member whose unused quota is closest to expiring, skipping any that are refused right now, using the usage it already records. A pool can instead declare `--preference listed`, which tries the members in the order the pool lists them, skipping only one that is refused right now. A member entry may itself name another pool (`pool:<name>`), which is ranked with its own policy and contributes its pick at that position, so "this identity first, then the fleet" nests the fleet rather than copying its member list; cycles are refused. Members that hold the same login (the same account in the same organisation) share one quota window, so a pool ranks them as one candidate and never fails over from one to the other; `pool add`, `pool set` and `doctor` warn when a pool lists two of them. See [docs/configuration-model.md](docs/configuration-model.md#pools-picking-an-account-at-launch). On a terminal, `agent-shim run` asks which identity to run as when none resolves, when a pool pick would change account, or when the identity is refused right now (`--pick` forces the question, `--no-pick` never asks); see [docs/configuration-model.md](docs/configuration-model.md#choosing-the-identity-at-launch-the-picker).

Every top-level entry in `~/.claude` is classified into one of five categories, shipped as a default map (`crates/agent-shim-core/data/categories.default.json`):

| Category | Default shared? | Example entries |
|---|---|---|
| `secret` | **Never** — hardcoded, cannot be overridden by any configuration layer | `.credentials.json`, `backups`, `settings.json.bak*` |
| `runtime` | No | `daemon*`, `.git*`, `.DS_Store`, `mcp-needs-auth-cache.json`, `codex-quota.json`, `file-transfers`, `bridge-spawn`, `child-logs`, `shell-snapshots`, `statsig`, `telemetry`, `stats-cache.json`, `usage-data`, `ide`, `cache`, `scheduled_tasks.lock`, `policy-limits.json*`, `remote-settings.json*`, `state` |
| `history` | Yes | `projects`, `sessions`, `session-env`, `teams`, `tasks`, `todos`, `history.jsonl`, `transcripts`, `paste-cache`, `file-history`, `plans`, `workflows`, `jobs`, `debug`, `downloads`, `chrome` |
| `knowledge` | Yes | `skills`, `output-styles`, `agents`, `rules`, `memory`, `commands`, `plugins`, `hooks`, `AGENTS.md`, `CLAUDE.md`, `README.md` |
| `settings` | Yes | `settings.json`, `settings.local.json` |

Sharing composes through a cascade (shipped defaults, then a user-global override, then the active configuration profile, then directory rules for `$PWD`, shallowest to deepest); a specific path override always outranks a category default regardless of which layer set it. A committed `.agent-shim.json` at a project's root makes this portable: anyone who clones the repo and runs `claude` inside it gets the same isolation rules with no local setup.

`claude` refuses to launch while `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN` or a `CLAUDE_CODE_USE_BEDROCK`/`VERTEX`/`FOUNDRY` variable is set in the environment, because those outrank every identity's stored credential and would make all identities authenticate as the same account. Opt in deliberately with `AGENT_SHIM_ALLOW_AMBIENT_CREDENTIAL=1` for one launch or `agent-shim identity set <name> --allow-ambient-credential`.

Providers and identities take their token from one `credential` block: an ordered list of sources (`env`, `file`, `command`, and the `op` and `keychain` presets, plus a `literal` placeholder for a local proxy), tried in turn, and a target (`bearer`, `apiKey`, or `oauthToken` for an identity). An identity's token reaches the child's environment only; a provider's never reaches the child at all (the front door attaches it at the provider's route, which is also what lets provider inference and Remote Control share one session). `check`, `doctor` and `--json` report the source kind and target, never the value.

The full mechanics, including the credential block, the merge algorithm, conditional sharing rules (age, size, git branch, environment), the ambient-credential launch guard, and how `~/.claude/projects/` history is pattern-matched, are in [docs/configuration-model.md](docs/configuration-model.md). Worked examples are in [docs/examples.md](docs/examples.md).

## CLI reference

Every command is `agent-shim <noun> <verb> [name] [options]`, over the nouns `identity`, `profile`, `pool`, `provider`, `model`, `route`, `rule` and `job`, plus the top-level `run`, `configure`, `check`, `doctor`, `usage`, `update` and the others; `claude @<identity>` is the same as `agent-shim run @<identity>` once `agent-shim shim enable` has run. The full list of commands with every flag is in [docs/cli-reference.md](docs/cli-reference.md#full-command-list), and `agent-shim --help` and `agent-shim <noun> --help` print it from the installed version.

Every `list`, `show`, `check`, `doctor` and `headroom status` prints text by default and JSON with `--json`, and so do the mutating commands (`add`, `set`, `remove` and `use` on identities, profiles, providers, pools, routes and rules), which print one object naming the `action`, the `kind`, the `name` and, for a creation or update, the stored `value`; `route remove` also names each key it took as `removed`. `identity rename` prints its report of what it rewrote (and with `--move` moved) as the `value`, with the `action` `planned` under `--dry-run`. Prompts appear only when standard input is a terminal; without one, a command that needs input fails with the option that supplies it (a `remove` needs `--yes`). Failures print as `agent-shim: <message>` and exit 1, usage errors exit 2, a selected provider or identity whose credential block yields no token exits 64. `agent-shim completion <bash|zsh|fish>` prints a shell completion script.

`agent-shim check [path]` resolves the full cascade for a directory without touching the farm, and is the primary way to answer "why is X shared or hidden here". `agent-shim doctor` audits the whole `~/.agent-shim` config graph at once: every identity (and every link in its farm that leads nowhere, which `agent-shim identity resync <name>` repairs without launching), profile, `extends` chain, provider (naming the exact replacement for a file still in the format before the credential block) and directory rule, plus whether the right `agent-shim` is the one actually on `PATH`.

The per-setting flag and environment-variable table (global, one-off, and directory-scoped forms of every setting) and the file-precedence rules `configure` uses when writing a toggle are in the same [docs/cli-reference.md](docs/cli-reference.md).

## Architecture

One binary backs both `claude` and `agent-shim` and dispatches on the name it was run under. The repository is a Cargo workspace:

```
crates/          # the binary, the pure domain logic, the front door, networking and the platform layers
tests/           # the conformance runner
tools/           # developer tools that are never published
xtask/           # schemas, width tables, repository checks, git hooks, releases and npm packaging
schema/          # the published JSON Schemas, written from the types that read the files
conformance/     # language-neutral cases for the pure behaviour
install.sh       # downloads, verifies and installs the latest release binary
```

The crates and their modules, error reporting and how the front door, headroom and the resolver work are in [docs/architecture.md](docs/architecture.md).

## Releases

Commits follow [Conventional Commits](https://www.conventionalcommits.org/); every push to `main` that passes the required jobs decides from them whether to release, then builds each platform's native binary and publishes it. See [docs/release-process.md](docs/release-process.md).

## Testing

`just test` runs the workspace's tests against a throwaway agent-shim home. The pure behaviour is held to the language-neutral corpus in [conformance/](conformance/README.md); the rest is covered by unit and end-to-end tests. See [docs/testing.md](docs/testing.md).

## Development

```bash
just install-hooks   # once per clone: git hooks and the secret-redaction filter
just check           # everything a change must pass
just build           # target/release/agent-shim
```

The toolchain is pinned by `rust-toolchain.toml` and cargo is only run from `scripts/rust.sh`. Recipes, test isolation, the hooks and the filter are in [docs/development.md](docs/development.md).

## Schemas & Identity Environment Contract

All generated configuration schemas in [`schema/`](schema/) carry canonical raw GitHub `$id` URLs of the form `https://raw.githubusercontent.com/ExaDev/agent-shim/main/schema/<Name>.schema.json`, including:

- [`GlobalConfig.schema.json`](https://raw.githubusercontent.com/ExaDev/agent-shim/main/schema/GlobalConfig.schema.json)
- [`Identity.schema.json`](https://raw.githubusercontent.com/ExaDev/agent-shim/main/schema/Identity.schema.json)
- [`PortableConfig.schema.json`](https://raw.githubusercontent.com/ExaDev/agent-shim/main/schema/PortableConfig.schema.json) (`.agent-shim.json` / `.agent-shim.local.json`)
- [`ConfigProfile.schema.json`](https://raw.githubusercontent.com/ExaDev/agent-shim/main/schema/ConfigProfile.schema.json)
- [`DirectoryRules.schema.json`](https://raw.githubusercontent.com/ExaDev/agent-shim/main/schema/DirectoryRules.schema.json)

Downstream session tools such as [`ExaDev/agent-session`](https://github.com/ExaDev/agent-session) discover active multi-identity storage roots without moving Keychain-sensitive directories via the exported environment contract in [`crates/agent-shim-core/src/paths.rs`](crates/agent-shim-core/src/paths.rs):

| Variable | Role |
| --- | --- |
| `AGENT_SHIM_IDENTITY_ID` | Active `agent-shim` identity identifier exposed to child processes |
| `AGENT_SHIM_HOME` | Override for `~/.agent-shim` (falls back to `~/.claude-use` when present in place) |
| `CLAUDE_CONFIG_DIR` | Exact per-identity Claude Code configuration root (`<root>/identities/<id>`, never relocated) |
| `CLAUDE_CODE_TASK_LIST_ID` | Per-identity Claude Code task list root |

## Contributing

Issues and pull requests are welcome. Please keep the tool itself free of assumptions about any particular organisation, client, or directory layout — it should work the same for anyone. Governance details (contribution sign-off requirements, code of conduct, review process) aren't decided yet and will be added here before the repository is opened up beyond its initial maintainers.

## References

- [docs/configuration-model.md](docs/configuration-model.md): identities, configuration profiles, category-based sharing, the cascade merge algorithm, directory rules, conditional matching, portable `.agent-shim.json`, `~/.claude/projects/` pattern matching, providers, headroom routing, and launch flags.
- [docs/cli-reference.md](docs/cli-reference.md): the full flag and environment-variable table, `configure`'s file-write precedence, and the `check`/`doctor` debugging commands.
- [docs/examples.md](docs/examples.md): worked configuration examples and a permutation reference.
- [docs/architecture.md](docs/architecture.md): the crates and their modules, error reporting, the front door, headroom and the resolver.
- [docs/release-process.md](docs/release-process.md): how commits become releases, what is built and published, and how pull requests merge.
- [docs/testing.md](docs/testing.md): the conformance corpus, unit and end-to-end tests.
- [docs/installation.md](docs/installation.md): every install channel in full, with the platform support matrix.
- [docs/development.md](docs/development.md): commands, test isolation, git hooks and the secret-redaction filter.
- [docs/headroom-measurement.md](docs/headroom-measurement.md): measuring what headroom's transforms are worth on real conversations, offline: the replay method, the cache-weighted cost model and its limits.
- [docs/rc-interception-rig.md](docs/rc-interception-rig.md): the Remote Control interception rig: bring-up, per-host TLS proof, teardown, and the manual login step.
- [docs/rc-web-client.md](docs/rc-web-client.md): the self-hosted Remote Control web client: the page the door serves behind its control token for browser control of its sessions, how it authenticates and speaks the typed API, and how it is tested.
- [docs/rc-slash-commands.md](docs/rc-slash-commands.md): what a slash command sent over Remote Control does, why only a person's runs, and the goal and compaction verbs with the Claude Code versions they are verified on.
- [docs/rc-questions.md](docs/rc-questions.md): how a Remote Control session's own multiple-choice question reaches the door, how `frontdoor rc pending` lists it, and the answer `frontdoor rc answer` writes.
- [docs/rc-agent-events.md](docs/rc-agent-events.md): the task and subagent lifecycle events a Remote Control session's read stream carries, and the keys that join them to the transcripts on disk.
- [docs/rc-session-events.md](docs/rc-session-events.md): one event stream across every observed Remote Control session (appearances and endings, worker state changes, pending-request births and retirements), its cursors and resume, and the explicit expiry when a cursor can no longer be honoured.
- [docs/agent-transcripts.md](docs/agent-transcripts.md): how Claude Code lays out a session's subagents, forks, workflow runs, tasks, teams and jobs on disk, and which fields are always present.
- [docs/claude-code-service-contracts.md](docs/claude-code-service-contracts.md): captured contracts of Claude Code's own service calls (connectors, artifacts, Remote Control, tool surfaces, login renewal), including a live cross-login probe against two real logins.

## License

[MIT License](LICENSE).
