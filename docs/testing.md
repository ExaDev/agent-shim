# Testing

`just test` runs the whole workspace's tests against a throwaway `AGENT_SHIM_HOME`. No test touches a real identity, the real Claude Code configuration or the network beyond the loopback.

## The conformance corpus

`conformance/` holds language-neutral cases for the pure parts: the resolver and its cascade, configuration parsing, usage and pool ranking, the statusline, help text and argument parsing, and more. Its format is in [conformance/README.md](../conformance/README.md), and `tests/agent-shim-conformance` runs it. A change to the behaviour of a function the corpus covers is a change to its cases, and a new test for such a function is a case rather than a unit test.

`xtask corpus scrub-check` fails when a file under `conformance/` holds something shaped like a real credential, identifier, address or home-directory path.

## Unit tests

Each module tests what the corpus cannot say: behaviour over an injected filesystem, clock or process table. Nothing pure reads the machine directly, so most of this needs no real files.

## End-to-end tests

The tests under each crate's `tests/` directory run the real binary or daemon with a state root of their own: configuration commands, launches against stand-in clients, the front door with its TLS and handovers, Remote Control, the headroom supervisor over real unix sockets, the MCP server and self-update.

## Beyond the test run

- `just lab` runs the Remote Control self-host lab against a real Claude Code binary.
- `just verify-claude-code` checks a Claude Code release against the Remote Control verbs.
- `scripts/rc-interception-rig.sh` captures a real session in a container; see [rc-interception-rig.md](rc-interception-rig.md).
