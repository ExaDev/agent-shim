# Installation

Every channel installs `agent-shim`, a native binary, and none of them installs a `claude` command. [Claude Code](https://claude.com/claude-code) must already be installed.

| Platform | install.sh | Homebrew | npm | Scoop |
| --- | --- | --- | --- | --- |
| macOS arm64 and x64 | yes | yes | yes | no |
| Linux x64 and arm64 | yes | yes | yes | no |
| Windows x64 and arm64 | no | no | yes | yes |

The Linux binary needs glibc 2.35 or later (Ubuntu 22.04, Debian 12), on every channel. Distributions built on musl, such as Alpine, are not supported.

## install.sh (macOS and Linux)

```bash
curl -fsSL https://github.com/ExaDev/agent-shim/releases/latest/download/install.sh | sh
```

It downloads the latest release's binary for the running platform, verifies its checksum and installs it as `agent-shim` in `~/.local/bin` (or `$AGENT_SHIM_INSTALL_DIR`). Your existing `claude` command is left untouched.

## Homebrew (macOS and Linux)

```bash
brew install ExaDev/agent-shim/agent-shim
```

## Scoop (Windows)

```powershell
scoop bucket add agent-shim https://github.com/ExaDev/scoop-agent-shim
scoop install agent-shim
```

Scoop cannot rename a package, so the bucket also keeps a `claude-use` manifest that mirrors every release.

## npm

```bash
npm install -g agent-shim
npx agent-shim identity list
```

The package is a small script, run by Node 18 or later, that starts the binary of the platform package npm installed beside it (`@exadev/agent-shim-<os>-<cpu>`). Optional dependencies must not be skipped (`--no-optional`, `--omit=optional`). It installs both the `agent-shim` and `claude-use` commands. `claude-use` is also published under its own name.

The same packages are on GitHub Packages, with the wrappers named `@exadev/agent-shim` and `@exadev/claude-use`, for anyone who already authenticates there. GitHub Packages requires a token with `read:packages` even for public packages:

```bash
echo "@exadev:registry=https://npm.pkg.github.com" >> ~/.npmrc
echo "//npm.pkg.github.com/:_authToken=<a GitHub PAT with read:packages>" >> ~/.npmrc
npm install -g @exadev/agent-shim
```

## The `claude` command

`agent-shim run [args...]` reaches the same launcher a `claude`-named binary would, so nothing further is needed. For the shorter `claude @<name>` form:

```bash
agent-shim shim enable    # creates `claude` beside agent-shim
agent-shim shim disable   # removes it
```

On Windows an npm install cannot do this, since `PATH` holds a script and the binary stays inside `node_modules`; install with Scoop instead.

## Updating

`agent-shim update` brings an installation to the newest release: it compares the version the `releases/latest` redirect points at with the running one and, unless `--check` only reports, downloads that release's binary, verifies its checksum and installs it over the running one, under a lock. An installation a package manager owns refuses and names that channel's own command (`brew upgrade agent-shim`, `npm install -g agent-shim@latest`, `scoop update agent-shim`).

Launches can update too, set by `update.mode` in the global `config.json` (`agent-shim update --mode <mode>` writes it):

- `off`, the default, never touches the network at launch.
- `notify` checks at most once a day and prints one line on standard error naming a newer release.
- `auto` also applies it in the background and then replaces the serving front door.

The check never delays, blocks or fails a launch.

A running front door turns itself over when the installed binary is replaced on disk, handing its listening sockets to the new one. Sessions already running keep the version they started with until they restart.
