#!/bin/sh
# Tests scripts/publish-with-retry.sh against a stand-in for npm that fails in the ways npm does: how often it runs the publish and what status it ends with.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

# fake_npm <failures before success> <failure text> <failure status>: a program that counts its runs in $work/runs.
fake_npm() {
  : > "$work/runs"
  cat > "$work/npm" <<SCRIPT
#!/bin/sh
echo run >> "$work/runs"
runs=\$(wc -l < "$work/runs" | tr -d ' ')
if [ "\$runs" -le "$1" ]; then
  echo "$2" >&2
  exit $3
fi
exit 0
SCRIPT
  chmod +x "$work/npm"
}

expect() {
  # expect <name> <expected runs> <expected status> <failures before success> <failure text> <failure status> [attempts]
  fake_npm "$4" "$5" "$6"
  status=0
  NPM="$work/npm" PUBLISH_RETRY_SECONDS=0 PUBLISH_ATTEMPTS="${7:-3}" sh "$here/publish-with-retry.sh" --access public >/dev/null 2>&1 || status=$?
  runs=$(wc -l < "$work/runs" | tr -d ' ')
  if [ "$runs" = "$2" ] && [ "$status" = "$3" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: expected $2 runs and status $3, got $runs runs and status $status"
    failures=$((failures + 1))
  fi
}

expect "a publish that succeeds runs once" 1 0 0 "" 0
expect "a transparency log error is repeated until it passes" 3 0 2 "npm error code TLOG_CREATE_ENTRY_ERROR" 1
expect "a transparency log error that never clears ends after the attempts" 3 1 99 "npm error code TLOG_CREATE_ENTRY_ERROR" 1
expect "the attempts are the setting's" 5 1 99 "npm error code TLOG_CREATE_ENTRY_ERROR" 1 5
expect "any other failure ends at once with its status" 1 7 99 "npm error code E403" 7
exit "$failures"
