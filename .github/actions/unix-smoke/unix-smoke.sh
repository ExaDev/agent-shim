#!/bin/sh
# unix-smoke.sh BINARY: runs the binary under a home of its own that holds nothing, where the only programs on PATH are the system's.
set -eu

binary=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
mkdir "$home/bin"
ln -s "$binary" "$home/bin/agent-shim"
chmod +x "$binary"

# expect STATUS ARGUMENT...: runs agent-shim, leaving what it prints in $home/out, and fails when it ends with another status.
expect() {
  wanted=$1
  shift
  status=0
  env -i HOME="$home" AGENT_SHIM_HOME="$home/state" PATH="$home/bin:/usr/bin:/bin" agent-shim "$@" >"$home/out" 2>"$home/err" || status=$?
  echo "agent-shim $*: exit $status"
  [ "$status" -eq "$wanted" ] || fail "expected exit $wanted"
}

fail() {
  echo "unix-smoke: $1" >&2
  cat "$home/out" "$home/err" >&2
  exit 1
}

expect 0 --version
cat "$home/out"
expect 0 --help
expect 0 identity list --json
[ "$(cat "$home/out")" = '[]' ] || fail "expected an empty list"
expect 0 statusline keys --json
expect 0 check --json

# doctor fails while there is no Claude Code to launch, and a fresh runner has none.
expect 1 doctor --json
grep -q 'Could not find a claude binary' "$home/out" || fail "expected doctor to fail for want of a claude"
printf '#!/bin/sh\n' >"$home/bin/claude"
chmod +x "$home/bin/claude"
expect 0 doctor --json
