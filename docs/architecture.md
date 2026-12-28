# Architecture

One binary backs both `claude` and `agent-shim`: it dispatches on the name it was run under, so installation needs only two names for the same file. Under `claude` every argument belongs to the launcher and the client; under `agent-shim` they are parsed against the command table in `crates/agent-shim/src/table.rs`.

## Workspace

The repository root is a Cargo workspace. Every build, lint and test goes through `scripts/rust.sh`, which pins the toolchain `rust-toolchain.toml` names and runs against the committed lock file.

| Path | What it holds |
| --- | --- |
| `crates/agent-shim` | The `agent-shim` binary: the command table and its parser, every command, the launchers, pool supervision, the headroom supervisor, the MCP server and self-update. |
| `crates/agent-shim-core` | Domain logic with no operating system: configuration shapes and stores, the sharing cascade, usage and pool ranking, the statusline renderer, identity rename, credential resolution and the Codex and Antigravity translations. Everything it needs from a machine arrives through a trait. |
| `crates/agent-shim-host` | What only a machine knows: time zones and locale formats, URLs, the macOS Keychain, the directory watcher and the terminal prompts. |
| `crates/agent-shim-os` | The Unix system calls the standard library lacks, behind safe functions. |
| `crates/agent-shim-win` | The Windows system calls, the one crate that may contain `unsafe`. |
| `crates/agent-shim-net` | TLS interception, certificates, the DNS-bypassing dialler and the HTTP and Unix-socket clients and servers. |
| `crates/agent-shim-claude-print` | The client of `claude --print`'s stream-JSON protocol. |
| `crates/agent-shim-door` | The front door daemon: listeners, the request pipeline, providers, lending, background keepers, the control API and Remote Control. |
| `tests/agent-shim-conformance` | Runs the language-neutral corpus under `conformance/` against the crates. |
| `tools/agent-shim-dev` | Developer tools that are never published: the Remote Control labs and rigs, the capture decoders, the headroom measurement and the claude-hud inventory. |
| `xtask` | Repository tasks: schemas, width tables, repository checks, git hooks, releases and npm packaging. |
| `schema/` | The published JSON Schemas, written by `xtask schema` from the types that read the files. |

Which crate may depend on which third-party crate is written in `deny-boundaries.toml`, and the allowlist itself, with a reason per crate, in `deny.toml`. `unsafe_code` is forbidden everywhere but `agent-shim-win`; `xtask lint-config` holds every crate to the workspace lints.

## Modules

### `agent-shim`

- `cli/check.rs`: CLI handler for `agent-shim check`.
- `cli/codex.rs`: CLI handlers for `agent-shim codex status`, `login` and `logout`.
- `cli/completion.rs`: CLI handler and shell script generators for `agent-shim completion <shell>`.
- `cli/configure.rs`: Interactive `agent-shim configure [path]` command and 3-tier write-target precedence.
- `cli/credential.rs`: CLI handlers for `agent-shim credential <store|warm|forget|push>` and hidden `__identity-lock-v1 <name>`.
- `cli/doctor.rs`: CLI handler for `agent-shim doctor`.
- `cli/error.rs`: CLI error taxonomy, exit status mapping, and fatal error reporter.
- `cli/format.rs`: Shared CLI execution context, stdout/stderr capture (`CliIo`), JSON/mutation output formatting, and interactive removal confirmation.
- `cli/frontdoor.rs`: CLI handler for `agent-shim frontdoor status|restart|start`; `rc` is in `super::rc`.
- `cli/headroom.rs`: CLI handlers for `agent-shim headroom status|enable|disable`.
- `cli/identity.rs`: CLI handlers for `agent-shim identity <add|list|show|set|grant|revoke|remove|rename|use|resync|resolve-conflicts>` and the `@<name>` shortcut.
- `cli/job.rs`: CLI handlers for `agent-shim job <add|list|show|remove|run>`, `__open-window`, and `__run-job`.
- `cli/mcp.rs`: CLI handlers for `agent-shim mcp` and `mcp permissions show|allow|deny`.
- `cli/mod.rs`: Native Rust CLI command handlers, error taxonomy, custom parsers, and output formatters.
- `cli/model.rs`: CLI handlers for `agent-shim model <explain|match|add|set|remove|tier|price|same|distinct|unassert|family|list>`.
- `cli/parsers.rs`: Shared CLI argument/environment parsers and validation helpers.
- `cli/pool.rs`: CLI handlers for `agent-shim pool <add|set|list|show|remove|use|pick>`.
- `cli/profile.rs`: CLI handlers for `agent-shim profile <add|set|list|show|remove|use>`.
- `cli/provider.rs`: CLI handlers for `agent-shim provider <add|set|list|show|models|remove|rename|unalias>`.
- `cli/rc.rs`: CLI handler for `agent-shim frontdoor rc`.
- `cli/route.rs`: CLI handlers for `agent-shim route <list|set|remove>`.
- `cli/rule.rs`: CLI handlers for `agent-shim rule <add|set|list|show|remove>`.
- `cli/session.rs`: CLI handlers for `agent-shim session <list|show>`.
- `cli/shim.rs`: CLI handlers for `agent-shim shim <enable|disable>`.
- `cli/statusline.rs`: CLI handler for `agent-shim statusline keys`.
- `cli/update.rs`: CLI handler for `agent-shim update`.
- `cli/usage.rs`: CLI handlers for `agent-shim usage` and `agent-shim account show`.
- `dispatch.rs`: Running the command a command line names.
- `entry.rs`: How the binary is entered.
- `headroom/commands.rs`: Real host wiring for headroom status, supervisor, trust bundle resolution, and routing commands.
- `headroom/ensure.rs`: Launcher-side headroom daemon coordination.
- `headroom/log_rotation.rs`: Size-capped copy-and-truncate log rotation and bounded UTF-8 tail reading.
- `headroom/mod.rs`: Local headroom daemon orchestration, allowlist verification, log rotation, and routing commands.
- `headroom/settings.rs`: Token-saving settings inside the global `headroom` config block and their deterministic CLI/env/hash translation.
- `headroom/supervisor.rs`: Headroom daemon supervisor loop, PEP 440 specifier matching, escalating stop, allowlist verification/repair, log rotation, and idle shutdown.
- `help.rs`: The help text, formatted as commander formats it.
- `launcher/claude.rs`: Complete Claude launch decision, dry resolution, preparation, execution, native bypass, headless `with_identity_claude`, and terminal flow.
- `launcher/codex.rs`: Codex launch orchestration, prefix argv parser, boundary flag validation, farm resync, and parent signal forwarding.
- `launcher/mod.rs`: Claude and Codex launch orchestration, farm disk I/O, credential/hold/lock ports, pool usage refresh, interactive identity picker, and setup wizards.
- `launcher/picker.rs`: Interactive identity picker orchestration.
- `launcher/pool.rs`: Pool launch resolution, member provider resolution, and Anthropic usage refresh.
- `launcher/provider.rs`: Provider selection, credential resolution, routed-model credential preflight, and `/model` picker settings assembly.
- `launcher/real_ports.rs`: Real OS, disk, process, credential, hold, lock, executable discovery, and reachability ports.
- `launcher/wizards.rs`: Interactive identity/profile setup wizards and displaced-identity terminal recovery.
- `lib.rs`: The agent-shim command line.
- `main.rs`: The `agent-shim` binary.
- `mcp/command.rs`: CLI backing logic for `agent-shim mcp` and `agent-shim mcp permissions`.
- `mcp/mod.rs`: Stdio JSON-RPC MCP server, OpenAPI tool projection, permission store, and CLI command handlers.
- `mcp/permissions.rs`: Persistent MCP server permission store and directory watcher.
- `mcp/server.rs`: Hand-written stdio JSON-RPC 2.0 MCP server.
- `mcp/tools.rs`: Derives MCP tool specifications directly from the serving front door's OpenAPI document.
- `model.rs`: The shapes the command table is made of.
- `parse.rs`: The argument parser.
- `statusline.rs`: The `statusline` command on the real machine.
- `supervise/compaction.rs`: Proactive pre-exhaustion compaction decision, slot locking, and headless SDK compaction.
- `supervise/control.rs`: In-process Claude Code control plugin (`agent-shim-control`), file-based IPC (`requests/` and `results/`), unsupervised launch control registry (`launch-control/`), and Remote Control local target lookups.
- `supervise/hook_guard.rs`: Hook state-update serialization, pending announcement markers, and Stop hook summary transcript verification.
- `supervise/launch.rs`: Interactive supervised launch orchestration and private `--settings` staging.
- `supervise/marks.rs`: Supervised turn marks, hook settings generation, state recording, and the hidden `__supervise-mark` command.
- `supervise/mod.rs`: Interactive TTY pool supervision, in-process session control plugin, hook-state coordination, quota-refusal session migration, and live/post-move `/compact` orchestration.
- `supervise/mover.rs`: Quota-exhaustion detection and locked pool/account session movers.
- `supervise/ports.rs`: OS ports for pool supervision.
- `supervise/registry.rs`: Pool supervision session registry, session turn state, control plugin pointers, model-move requests, Remote Control bridge lookups, and `FarmFs` adapters.
- `supervise/supervisor.rs`: Core supervision async event loop and JSONL lifecycle diagnostics.
- `supervise/transcript.rs`: Incremental Claude Code transcript follower, `/goal` state tracker, and control-plugin user-turn counter.
- `table.rs`: The command table of agent-shim.
- `update/commands.rs`: Production OS/network ports, global config `update.mode` patching, `--restart-door` orchestration, and `agent-shim update` command runner.
- `update/launch_hook.rs`: Launch-time non-blocking 24-hour update cooldown stamp and background check hook.
- `update/mod.rs`: Self-update binary replacement, channel detection, launch-time background checks, and CLI handlers.
- `update/self_update.rs`: Self-update channel classification, version comparison, lock coordination, and atomic binary replacement (including first-class native `agent-shim-macos-x64` binary support).

### `agent-shim-core`

- `activity.rs`: What a session's transcript says about what the session is doing.
- `agents/live_tasks.rs`: Live subagent and background task stream state and disk-tree merge.
- `agents/mod.rs`: Pure readers and live-state mergers for Claude Code session transcripts, subagent hierarchies, task lists, and workflow runs.
- `agents/read.rs`: Pure on-disk session, subagent tree, task list, and workflow run reader.
- `agents/sessions.rs`: Cross-identity session discovery, deduplicated by real `projects/` directory path.
- `ansi.rs`: Escape sequences in text.
- `antigravity_core/mod.rs`: Pure Antigravity Gemini/Cloud Code translation, SSE relay state machine, quota pressure/header synthesis, recursive schema relaxation, and thought-signature store.
- `antigravity_core/quota.rs`: Antigravity quota pressure, exhaustion learning, unified header synthesis, and `agy` keyring envelopes.
- `antigravity_core/recursive_schema.rs`: Recursive `$defs.*` tool-schema relaxation on Cloud Code / Gemini 400 loop rejections.
- `antigravity_core/relay.rs`: Gemini / Cloud Code stream chunk -> Anthropic SSE frame + message aggregator state machine.
- `antigravity_core/signatures.rs`: Bounded FIFO store of Gemini thought signatures keyed by synthesized `tool_use` id.
- `antigravity_core/translate.rs`: Pure Anthropic Messages -> Google Gemini / Cloud Code translator and request builders.
- `bar_grid.rs`: Laying bars out in rows that share columns.
- `cache_file.rs`: What the statusline learns about sessions between refreshes, kept in files under its state directory, each one kind of state about one transcript.
- `canonical_json.rs`: JSON text with every object's keys in sorted order, so two values holding the same data give the same text however their keys were ordered.
- `cascade_loader.rs`: Loading the configuration files a launch's cascade is built from, and resolving the statusline's settings through it.
- `check_report.rs`: Pure `agent-shim check` diagnostics, shared guard/sign-in/reachability helpers, and anti-inheritance environment tracking.
- `classify.rs`: Classifying the top-level entries of `~/.claude` into the categories a configuration shares by.
- `claude_print_protocol.rs`: Pure protocol codecs for the Claude Code `--input-format stream-json --output-format stream-json` headless transport used in place of `@anthropic-ai/claude-agent-sdk` (`0.3.319`).
- `claude_shim.rs`: Managing and identifying the optional `claude` command shim (`agent-shim shim enable|disable`) and checking `PATH` resolution / shadowing.
- `codex_core/anthropic.rs`: Loose Anthropic Messages API request validation shared by Codex and Antigravity translators.
- `codex_core/auth.rs`: Pure Codex OAuth auth.json parsing/merging, constants, and catalogue credential fingerprints.
- `codex_core/events.rs`: Incremental byte-stream SSE JSON parser and Codex Responses event models.
- `codex_core/identity.rs`: Codex categories, ambient-credential guard, `CODEX_HOME` resolution, and app-server schemas.
- `codex_core/mod.rs`: Pure Codex translation, SSE stream/relay state machines, quota header synthesis, auth file merge/validation, app-server schema parsers, and ambient guards.
- `codex_core/quota.rs`: Codex rate-limit header translation, forwarding filter, and statusline sidecar snapshot.
- `codex_core/relay.rs`: Codex Responses API SSE event -> Anthropic SSE frame + message aggregator state machine.
- `codex_core/translate.rs`: Pure Anthropic Messages -> OpenAI Codex Responses API request translator.
- `colour.rs`: Colours as three channels.
- `config_counts.rs`: What the session's configuration holds that shapes its context, as counts.
- `config_parse.rs`: Parsing a configuration document as one of its shapes with the answers the Zod schemas give.
- `config_read.rs`: Reading the exact text of a configuration file as `JSON.parse` reads it, keeping the order its members were written in, which a map cannot.
- `config_schema.rs`: The shapes the configuration files are read as.
- `config_schemas.rs`: The schemas the configuration files are published as, written from the json-shape types that read them, so what is read, what the published schema says and what the declarations say cannot differ.
- `config_shapes.rs`: The configuration shapes defined as json-shape types.
- `config_store.rs`: Writing a configuration file the way `JSON.stringify(value, null, 2)` writes it, and the atomic store around it.
- `context_frame.rs`: The context window frame the statusline's elements draw from.
- `cost.rs`: What a session costs and how an amount is written.
- `credentials/cache.rs`: Credential cache schemas, TTL/freshness evaluation, owner-isolated file cache storage, and status formatting.
- `credentials/lending.rs`: Login lending grants, stored lender login parsing, and pure routing/merging helpers for Remote Control, Artifacts, Connectors, Tool Surfaces, and Web Search.
- `credentials/mod.rs`: OS-free credential resolution, secret-free summaries, cache integration, and login lending grant evaluation.
- `daily_ledger.rs`: Today's spend across every session seen on this machine, kept as one file per session per local day under the statusline's state directory.
- `directory_rules.rs`: Directory rules.
- `doctor/checks.rs`: Pure diagnostic helpers for `agent-shim doctor`.
- `doctor/format.rs`: Human-readable formatting for `super::report::DoctorReport`.
- `doctor/mod.rs`: Offline configuration & runtime graph diagnostics (`agent-shim doctor`).
- `doctor/report.rs`: Pure `run_doctor` aggregator over pre-loaded files and host probes.
- `door_api_issues.rs`: Why an input of the door's typed API is refused.
- `door_api_shapes.rs`: Unified control-plane, Remote Control, configuration, lifecycle, launch, agent-trees, and event-stream JSON shapes, OpenAPI 3.2.0 schema rendering, and input/output validation for the front door API (`control_api`).
- `elapsed_window.rs`: Whether a window of time has passed since a stamp, with a clock that may step backwards.
- `elements.rs`: The statusline's header segments.
- `enrich.rs`: What the door knows about a session, folded into the statusline's summary.
- `families.rs`: Model families.
- `graphemes.rs`: The user-perceived characters of a text.
- `headroom.rs`: What headroom's proxy reports having saved a session.
- `identity_records.rs`: Identities as their storage knows them.
- `identity_rename/credential_sources.rs`: Re-pointing `file` and `keychain` credential sources when a `--move` relocates an identity directory and token file, and detecting unrewritable path/service references inside `command`, `op`, or unreadable files.
- `identity_rename/engine.rs`: Transactional identity rename (`rename_identity`, `describe_identity_rename`), physical identity move (`move_identity`, `describe_identity_move`), journal discard (`discard_rename_journal`), and pure state-rewrite helpers.
- `identity_rename/journal.rs`: Durable move journals (`identity-renames/<pair>.json`), interrupted name-only rename records (`identity-name-renames/<pair>.json`), and unfinished-rename guards shared across identity add, remove, and rename.
- `identity_rename/locations.rs`: Exhaustive classification of every field in `LayoutPaths` with respect to identity renames (`--move` vs name-only).
- `identity_rename/locks.rs`: File-backed identity resync and identity-names locks over `ConfigFs`.
- `identity_rename/mod.rs`: Pure, OS-free transactional identity rename and `--move` state machine.
- `identity_sessions.rs`: Which processes are sessions running against an identity's directory, told by the configuration directory in each process's own environment.
- `identity_store.rs`: Reading the name and label of a stored identity, for the statusline to draw beside its id.
- `iso_time.rs`: Reading an ISO 8601 timestamp as milliseconds since the epoch.
- `json_fault.rs`: Reading text as `JSON.parse` does, so that what it accepts is accepted here and a message agent-shim 18 passes on from the runtime reads the same.
- `json_read.rs`: Reading the JSON the statusline keeps between refreshes as the schemas that wrote it read it.
- `keys.rs`: The list of every statusline setting, as `statusline keys` prints it.
- `launcher_core/argv.rs`: Parsing the launcher's own argv (`@name`, `--identity`, one-off launch flags), splitting `$CLAUDE_EXTRA_FLAGS`, and checking `--native` flag conflicts.
- `launcher_core/catalogue.rs`: Provider model catalogue parsing, filtering, URL derivation, caching digests, safe logged-text quoting, and step timeout bounds.
- `launcher_core/claude_session.rs`: Claude Code conversation targeting, transcript context sizing, and supervised argv/settings helpers.
- `launcher_core/claude_subcommand.rs`: Detecting Claude Code subcommands in passthrough argv so non-session invocations skip session flags.
- `launcher_core/cli_override.rs`: One-off `--category`, `--share`, `--hide`, and `AGENT_SHIM_*_OVERRIDE` cascade builder.
- `launcher_core/farm.rs`: Farm filesystem abstraction, pure in-memory test double, farm resync state machine, interrupted swap recovery, conflict resolution, and dangling link discovery.
- `launcher_core/flags.rs`: Resolved launch flags, proxy bypass checks, launch hold, frontdoor/capability wire constants, and child environment assembly.
- `launcher_core/identity.rs`: Identity/config-profile precedence decisions, cascade loading over `ConfigFs`, directory selections, and pool-member provider resolution.
- `launcher_core/launch_records.rs`: Live per-launch ownership records (`launches/<pid>.<token>.json`) protecting active launches during renames.
- `launcher_core/lock.rs`: Pure per-identity resync lock state machine (`identities/.<id>.lock`).
- `launcher_core/mod.rs`: Pure launcher state machines, argv/override/session parsing, identity & cascade loading, picker & model-picker logic, catalogue models, reports, locks, and farm resync.
- `launcher_core/model_picker.rs`: `/model` picker row generation for single providers (`http`, `codex`, `antigravity`) and multi-provider routing.
- `launcher_core/picker.rs`: Pure picker trigger decision logic and entry label formatter.
- `launcher_core/report.rs`: Terminal log styling, launch banner report rendering, diagnostic lines, and account/quota summaries.
- `layout.rs`: Laying the statusline's header segments and rows out in lines.
- `legacy.rs`: The names this tool answered to before its rename, which a call may still arrive under.
- `lib.rs`: The pure parts of agent-shim, free of the operating system.
- `memory.rs`: How much memory a machine uses, read from what the operating system prints.
- `messages.rs`: Every piece of text the statusline writes in words, by stable id and language.
- `model_id.rs`: Claude model ids.
- `model_refs.rs`: The model refs a `models` block names.
- `models.rs`: Model identity and tiers.
- `models_wire.rs`: The model-name functions (identity and relation, tiers, families) as JSON in and JSON out.
- `names.rs`: The names a stored file may have.
- `numbers.rs`: Number formatting that agrees with JavaScript's, which differs from Rust's on exact ties.
- `palette.rs`: Painting text in the statusline's colours.
- `path_join.rs`: Joining and normalising paths as Node's `path.join` does, on the POSIX form the statusline's paths are written in.
- `path_norm.rs`: Writing the paths of directory rules the way the directory they name is written, so a rule is compared with a real directory.
- `paths.rs`: Where the state root keeps each thing.
- `payload.rs`: The client's statusline payload.
- `platform.rs`: Which cloud platform or plan a session runs on, as claude-hud labels it, from the environment and the model id.
- `pools.rs`: Pools.
- `ports.rs`: What the statusline reads from the machine it runs on, so an element stays a pure function of its input and a test hands it a fake.
- `profile_edits.rs`: The edits a `profile set` makes to a configuration profile, each as the change to the profile's own fields.
- `project_path.rs`: How the statusline names the project and the directories added to a session.
- `provider_edits.rs`: The definition a `provider add` or `provider update` produces before it is validated and written.
- `provider_files.rs`: Provider files.
- `proxy_bypass.rs`: Whether an entry of the proxy bypass list is written as the proxy variable can hold it.
- `reader.rs`: What the session's transcript says, read through the ports and kept between refreshes.
- `record.rs`: The part of one transcript line the statusline reads, as the record schema reads it.
- `render.rs`: The built-in statusline, laid out and coloured.
- `resolve/conditions.rs`: Evaluating the `when` of an entries rule.
- `resolve/decide.rs`: Deciding, for each entry of `~/.claude`, whether it is shared.
- `resolve/extends.rs`: Linearising a configuration profile's `extends` graph into the layers of the cascade.
- `resolve/flatten.rs`: Cascade phase one.
- `resolve/json.rs`: How the resolver reads its inputs from JSON and writes its results as JSON, in one place.
- `resolve/matching.rs`: Matching `~/.claude` paths against the patterns of a configuration's entries, and ranking two rules that match the same path.
- `resolve/mod.rs`: Resolving which of a configuration's sharing rules decide each entry of `~/.claude`, and what the farm of links built from them holds.
- `resolve/pipeline.rs`: The whole resolution for one launch, in one call.
- `resolve/plan.rs`: Planning the farm.
- `resolve/projects.rs`: Forward-only encoding of a real working directory into the single directory name Claude Code gives it under `~/.claude/projects/`.
- `resolve/reconcile.rs`: Reconciling a farm with the canonical `~/.claude` before it is rebuilt.
- `resolve/types.rs`: The shapes the resolver passes between its steps.
- `resolve/walk.rs`: Assembling the ordered layers of the cascade from the files that were read.
- `resolve/walk_policy.rs`: Which directories of `~/.claude` the walk that builds the entry facts must enter.
- `runtime_shapes.rs`: Runtime, telemetry, reporting, and coordination shapes defined via `trilean-json-shape`.
- `sanitise.rs`: Making text read from the machine safe to draw.
- `selection.rs`: How a virtual model chooses one member from its candidates.
- `selection_wire.rs`: The selection engine's functions as JSON in and JSON out.
- `selectors.rs`: The model-name grammar that routes a request by what it names rather than by a model.
- `session.rs`: What a session's transcript says about the session, folded one record at a time in file order.
- `session_format.rs`: How long a session has run and how long ago something happened.
- `sha256.rs`: SHA-256, for the digests the statusline keeps of call ids and names (not for anything a secret depends on).
- `shape.rs`: Checking that a JSON value has the shape a schema describes, with the same answers agent-shim 18's Zod schemas give for the shapes this project defines.
- `shell_quote.rs`: Writing text as one word a POSIX shell takes literally.
- `spawn_fault.rs`: The words for a program that could not be started, which are Node's.
- `speed.rs`: The output speed of a session, measured between two refreshes of the statusline.
- `statusline_command.rs`: The `statusline` command.
- `statusline_resolved.rs`: The statusline settings with every one decided.
- `statusline_settings.rs`: The statusline's settings.
- `statusline_shape.rs`: The statusline settings a configuration layer may write, as the one definition the checker, the published schemas and the generated declarations all come from.
- `stores/directory_rules.rs`: Directory rules store (`~/.agent-shim/directory-rules.json`).
- `stores/identities.rs`: Identities store (`identities/<id>/identity.json`, grants, tool logins, tokens, and name reader).
- `stores/jobs.rs`: Scheduled jobs store (`config.json` `jobs` section).
- `stores/mod.rs`: Configuration and state stores over `crate::config_store::ConfigFs`.
- `stores/models.rs`: Models configuration store (`config.json` `models` section).
- `stores/pools.rs`: Identity pools store (`config.json` `pools` section).
- `stores/profiles.rs`: Configuration profiles store (`~/.agent-shim/profiles/<name>.json`).
- `stores/providers.rs`: Providers store (`providers/<name>.json`), provider aliases (`provider-aliases.json`), and provider rename.
- `stores/route_overrides.rs`: Runtime route overrides store, matching, revision-cached reader, and consistency checks.
- `style.rs`: Drawing bars and writing figures.
- `tokens.rs`: The tokens a session has used, summed over every response its transcript records.
- `transcript_identity.rs`: The model and advisor of the newest assistant record the API served in a session's transcript.
- `truncate.rs`: Cutting text to a number of terminal columns without splitting what a person sees as one character, and keeping the escape sequences in it.
- `unicode_tables.rs`: The Unicode data the display width is computed from.
- `usage/mod.rs`: Pure usage scanning, rate-limit classification, unified 429 refusal synthesis, snapshot/log persistence, reset schedules, and pool ranking.
- `usage/pick.rs`: Use-it-or-lose-it pool member ranking, feasibility projection, prompt-cache stickiness, policy guard evaluation, and candidate text formatting.
- `usage/pool_pick.rs`: Store-backed pool graph loading, shared-login collapsing, nested pool cycle/missing-pool detection, and sticky `picks.json` persistence.
- `usage/rate_limit.rs`: Response rate-limit header extraction, Anthropic unified rate-limit parsing, and 429/402 limit vs quota-exhaustion classification.
- `usage/resets.rs`: Quota reset schedules and handled-stamp checkpoint persistence.
- `usage/scan.rs`: Incremental streaming scanners for Anthropic SSE and JSON response bodies.
- `usage/store.rs`: PID-sharded JSONL usage log and atomic per-identity usage snapshot store, plus read helpers and per-identity/provider summaries.
- `usage/unified_refusal.rs`: Translates third-party HTTP provider 429 quota-exhaustion refusals into Anthropic's unified `anthropic-ratelimit-unified-*` headers.
- `usage/windows.rs`: Typed usage snapshot/record structs, effective quota windows, launch quota warnings, plan tier classification, and shared-login account helpers.
- `usage_schema.rs`: The shapes of what the usage store writes.
- `usage_store.rs`: Reading what the usage store wrote.
- `vcs.rs`: The version control status of the session's working directory.
- `version_discovery.rs`: Claude Code binary version discovery and verified-version gating.
- `width.rs`: How many terminal columns a text takes, by the rules of the `string-width` package.

### `agent-shim-host`

- `anchor.rs`: IANA DST-aware window-opener anchors.
- `keychain.rs`: macOS Keychain backend (`security` CLI), `go-keyring-base64:` envelope unpacking, and Claude Code Keychain login copy/rollback planning.
- `lib.rs`: What the host machine knows that pure code cannot.
- `real_machine.rs`: What the statusline asks of the machine beyond reading files.
- `real_ports.rs`: The statusline's ports on the real machine.
- `tty_prompts.rs`: Raw-TTY interactive prompt engine replacing `@clack/prompts`.
- `wall_clock.rs`: A wall-clock time as `Intl.DateTimeFormat` writes it in a locale and a time zone.
- `watcher.rs`: Lightweight polling directory watcher (zero-dep replacement for `notify`).
- `web_url.rs`: WHATWG URL / IDNA helpers (confined to `agent-shim-host` via `deny-boundaries.toml`) matching JavaScript's `new URL` and `domainToASCII` semantics.

### `agent-shim-os`

- `fs.rs`: Unix filesystem metadata (`lstat`), modes (`chmod`), private writes, lockfiles, and symlink-traversal verification.
- `ipc.rs`: Unix domain socket helpers and `SCM_RIGHTS` file-descriptor passing for zero-downtime `SIGUSR2` frontdoor handover.
- `lib.rs`: The system calls the standard library lacks, behind safe functions.
- `net.rs`: Low-level Unix socket bind/connect helpers (source-port pinning for the interception-proof outbound dialer and reuseaddr TCP listeners).
- `process.rs`: Unix process inspection, signaling, zombie-aware liveness, and detached spawning.
- `tty.rs`: Unix TTY detection, window sizing, raw-mode RAII guards, and terminal reset.

### `agent-shim-win`

- `console.rs`: Windows Console API wrappers.
- `fs.rs`: Windows file-identity wrappers (`CreateFileW` + `GetFileInformationByHandle`) for cross-platform `same_directory` / hard-link / case-insensitive comparison.
- `lib.rs`: Safe wrappers around the Windows APIs the standard library lacks.
- `net.rs`: Windows networking FFI wrappers.
- `process.rs`: Windows process liveness (`OpenProcess` + `GetExitCodeProcess`) and detached process spawning flags (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`).

### `agent-shim-net`

- `authority.rs`: Dial authority parsing and canonicalization.
- `connect.rs`: Multi-mode CONNECT proxy, TLS MITM, ALPN-mirrored byte tap, verbatim WebSocket upgrade splicer, and fail-closed transparent SNI listener.
- `dial.rs`: Reserved source-port rotation, bind/connect failure classification, and outbound TCP/TLS dialer.
- `dns.rs`: Direct RFC 1035 A-record DNS client bypassing `/etc/hosts` and mDNS, plus `DoorLookup` (IP literal & RFC 6761 `localhost` shortcut).
- `error.rs`: Hand-written error enum for `agent-shim-net`.
- `http_client.rs`: Pooled HTTP/HTTPS keep-alive client, non-pooled Unix domain socket HTTP/1.1 client, streaming forwarder, hop-by-hop header filter, and sticky loopback listener helpers.
- `http_server.rs`: General-purpose HTTP/1.1 & TLS listener with graceful drain, force close, Unix listening-socket FD cloning for zero-downtime `SIGUSR2` handover, health check, and RFC 4122 UUID v4 generation backed by `ring::rand::SystemRandom`.
- `lib.rs`: Async networking, RFC 5280 X.509 CA/leaf minting, RFC 1035 DNS bypass, source-port rotation, TLS MITM/SNI/CONNECT proxy, HTTP/UDS clients, and probes.
- `prefixed_io.rs`: Buffered prefix reader prepended ahead of an async socket (replaces Node `socket.unshift`).
- `probe.rs`: Native async & sync frontdoor health, catalogue refresh, listener accept, and batch address-reachability probes replacing Node `worker_threads`.
- `tap.rs`: Byte-level stream tap, passthrough observer traits, capture seam, and bidirectional stream pump.
- `tls.rs`: `rustls` server/client configuration builders using the explicit `ring` crypto provider (no global process state mutation).
- `trust.rs`: Additive CA trust bundle resolution (`NODE_EXTRA_CA_CERTS` / `HEADROOM_CA_BUNDLE`).
- `x509.rs`: RFC 5280 X.509 CA and leaf certificate minting backed by `ring`, with upgrade compatibility for existing RSA-2048 CA keys written by older releases.

### `agent-shim-claude-print`

- `abort.rs`: Cooperative cancellation handle and signal backed by `tokio::sync::watch`.
- `error.rs`: Error types for the Claude Code `stream-json` subprocess client.
- `lib.rs`: Async stream-json client over `claude --input-format stream-json --output-format stream-json`, replacing `@anthropic-ai/claude-agent-sdk` for headless usage probes, 5h window opening, unattended scheduled jobs, and live `/compact` invocations.
- `operations.rs`: High-level headless operations built over `crate::ClaudePrintSession`.
- `session.rs`: Subprocess session manager speaking Claude Code's `stream-json` JSONL protocol.
- `usage.rs`: Anthropic `get_usage` response conversion to `UnifiedRateLimit` and freshness constants.

### `agent-shim-door`

- `antigravity.rs`: Antigravity `agy` keychain envelope resolver, quota cache, Cloud Code / Vertex / Gemini SSE client, local ACP JSON-RPC client, and Anthropic Messages translation mount.
- `capability.rs`: Launch capability presentation and constant-time SHA-256.
- `capture.rs`: Frontdoor self-identity tracking, best-effort log writing, credential redaction, and diagnostic JSONL capture.
- `codex.rs`: Codex OAuth (`auth.json`), Sign in with ChatGPT (PKCE / JWKS RS256 / token lifecycle), `codex app-server` JSON-RPC client, upstream client, and Anthropic Messages translation mount.
- `control_api.rs`: Unified front door control plane, Remote Control API, configuration CRUD, agent-tree reads, live event streams, OpenAPI 3.2.0 specification, and bespoke Remote Control HTTP routes.
- `custody.rs`: Thread-safe in-memory credential custody while provider requests cross the headroom hop.
- `door_client.rs`: TLS CA-pinned HTTP client for the front door's oRPC/REST control plane and bespoke Remote Control routes.
- `ensure.rs`: Client/launcher coordination ensuring the front-door daemon is serving, authenticates over TLS against the local CA, speaks a compatible wire protocol, and supports zero-downtime `SIGUSR2` handover and forced replacement.
- `events.rs`: The front door's events.
- `handover.rs`: `SIGUSR2` zero-downtime listening-socket handover protocol and safe Unix `SCM_RIGHTS` implementation.
- `headroom_routing.rs`: Headroom routing.
- `keepers.rs`: Frontdoor background keepers, catalogue & quota refreshers, Anthropic usage probe, window & job schedulers, headroom supervisor coordination, and expiring-quota tracker.
- `lending.rs`: Credential lending hooks at the frontdoor edge.
- `lib.rs`: Frontdoor daemon.
- `lineage.rs`: Constant-memory conversation thread SHA-256 lineage hashing.
- `listeners.rs`: Listener handle adapters, pre-pipeline `/healthz` + API dispatch, legacy `x-claude-use-*` header aliasing, load-weighted start health polling, and peer-PID attribution.
- `logged_text.rs`: Log-safe truncation and Unicode-control escaping.
- `openapi.rs`: The `OpenAPI` document of the door's typed API, written as agent-shim 18's generator writes it, so a client and the MCP server's tool schemas read one contract from either door.
- `passthrough.rs`: Streaming Anthropic-compatible HTTP/HTTPS passthrough route with 429 unified quota-refusal translation and bounded connect timeouts.
- `pipeline.rs`: Ordered request routing pipeline, streaming `RoutedResponse` adapter, response observer middleware execution, launch/hop admission, and dual pipeline assembly.
- `provider_route.rs`: Async provider credential resolution, live `auto` model discovery, cached catalogue reads, revision-cached provider reads, main-loop route tracking & rewriting, local-state fault refusal boundary, and full multi-kind route resolution.
- `rc_client_page.rs`: Self-hosted Remote Control web client page behind the per-generation control token.
- `rc_mirror.rs`: Upstream Remote Control mirroring relay, multi-controller hub, bounded shutdown, and production wiring for self-hosted & real-login tap sessions.
- `rc_questions.rs`: Remote Control `AskUserQuestion` parsing, choice validation, and answer resolution.
- `rc_self_host.rs`: Self-hosted Remote Control CCR v2 service, minting/backfill/doctor facts, launch & peer ownership attribution, local non-`/v1/` & OAuth host answers, and offline guard.
- `rc_session_commands.rs`: Remote Control session commands (`goal`, `compact`, `turn`), transcript goal/plugin-turn tracking, version-gated route selection, loopback self-host delivery, and live runtime wiring.
- `rc_sessions.rs`: Remote Control session tracker, owner-only credential store, live usage state, Claude Code session registry reader, and WebSocket frame reader.
- `rc_stream.rs`: Remote Control client stream attachment (`SseParser`, `RcStreamDial`, `RcStreamHub`) and upstream worker client (`RcUpstreamPorts`, `RcUpstreamWorker`).
- `rc_web_fetch.rs`: SSRF-hardened Remote Control worker web-fetch proxy.
- `rc_writes.rs`: Remote Control client-half write payloads, target routing, validation, and upstream delivery.
- `real_port.rs`: Production OS ports, safe sync-to-async network probes, listener readings, Keychain hooks, and real `FrontDoorPort` coordination.
- `registry.rs`: In-memory capability & session registry cache backed by `frontdoor/sessions/`.
- `replacement.rs`: Structured front-door replacement reason, signal, and exit log line formatters.
- `request_scan.rs`: Bounded request-body capture, replay-tee head scanning (`64 KiB`), and `POST /v1/messages` web-search lending substitution.
- `rest_query.rs`: The input a REST GET of the typed API carries in its query string, read as oRPC reads it.
- `route.rs`: Front-door routing primitives, internal header identification & stripping, `Content-Length` / `Content-Encoding` / 128 MiB Messages limit guards, buffered response transforms, and request-class parsing.
- `runtime.rs`: Full front door daemon assembly, production adapters, report builders, background keepers, and supervisor runtime.
- `splice.rs`: Byte-span editing for Messages request bodies (dropping schema-less server tools, rewriting `tool_reference` blocks, resolving `"model".
- `state.rs`: Durable front-door state, session registry records, launch route context, direct-port records, draining markers, and Codex home records.
- `supervisor.rs`: Front-door supervisor lifecycle, process-table liveness parsing, binary-turnover detection, graceful draining, `SIGUSR2` handover coordination, and fault-tolerant tick loop.
- `top_level_json.rs`: Zero-allocation JSON byte-span structural walkers for Messages request bodies.
- `usage_middleware.rs`: Post-write streaming usage & rate-limit capture middleware with gzip, deflate, and brotli decompression.
- `watchdog.rs`: Native OS-thread front-door event-loop stall watchdog and load-aware scheduling share math.

## Error reporting

An expected, user-facing failure is a `CliError` (`crates/agent-shim/src/cli/error.rs`), which prints as `agent-shim: <message>` and carries its exit status: 1 by default, 2 for a command line or environment value that is wrong or incomplete, including a command that needs input when standard input is not a terminal. A parse error, and a group named without one of its commands, exit 2 as well.

## Configuration files

Every file is JSON. It is checked against the shape its type declares, and the same declaration writes the published schema, so the two cannot disagree. A stored file holding a key this release does not know is read with a warning that names it, and writing the file keeps the key; a key inside a setting that is unknown is refused.

## The statusline

`agent-shim statusline` reads the client's payload from standard input, adds what the door knows (identity, account, usage windows, provider, routing, headroom savings), and either renders the line or gives the enriched payload to the renderer named in `AGENT_SHIM_STATUSLINE_CMD`. Elements, layout, settings and the palette are in `agent-shim-core`; everything they read from the machine comes through its `Ports` trait. Settings that cannot be used draw with the defaults and say why on standard error, except those given in `AGENT_SHIM_STATUSLINE`, which are refused.

## The headroom daemon

A launch that resolves headroom on never starts `headroom` itself: it takes the start lock, starts `agent-shim __headroom-supervisor` detached, and waits for the state file to name a live supervisor, a live daemon and a socket the daemon has answered on. The daemon binds no TCP port. It serves on `<root>/headroom/run/<supervisor-pid>.sock`, or under `/tmp/agent-shim-headroom-<digest>/` when that path is too long for a unix socket address, in a directory only its owner can enter; the front door checks ownership and permissions before it dials, which is what authenticates that hop. Behaviour, restarts and the allowlist are described in [configuration-model.md](configuration-model.md).

## The front door

One daemon per state root serves provider sessions and the CONNECT surface OAuth launches point `HTTPS_PROXY` at. It runs on a multi-threaded async runtime; work that may block a thread, such as reading the process table for a status answer or resolving a credential command, runs on blocking threads so it never holds up another session. A thread of its own watches for a stalled loop. When the binary on disk is replaced, the door hands its listening sockets to a successor over a unix socket, so no address closes. The door records the protocol it speaks in its state; a launcher stops a door of a lower protocol and replaces it on the same ports, and never downgrades a newer one.

## The resolver

The cascade is pure: filesystem, git and environment facts are passed in. `agent-shim check` runs the same resolution a launch does without touching the farm, which is the way to answer why something is shared or hidden.
