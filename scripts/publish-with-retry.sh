#!/bin/sh
# Runs `npm publish` with the given arguments, repeating it only while it fails with the transparency log's server error (`TLOG_CREATE_ENTRY_ERROR`), which Sigstore returns for a request it could not record and which says nothing about the package. Any other failure ends it at once with npm's own exit status. A publish that failed that way uploaded nothing, so repeating it is safe; the workflow's `published.already` guard covers a repeat of a publish that did go through.
#
# PUBLISH_ATTEMPTS is the most runs (default 3), PUBLISH_RETRY_SECONDS the pause before a repeat, which grows with each attempt (default 30), and NPM names the program to run, for the test.
set -u

attempts=${PUBLISH_ATTEMPTS:-3}
pause=${PUBLISH_RETRY_SECONDS:-30}
npm_command=${NPM:-npm}
log=$(mktemp)
trap 'rm -f "$log"' EXIT
attempt=1

while :; do
  status=0
  "$npm_command" publish "$@" >"$log" 2>&1 || status=$?
  cat "$log"
  if [ "$status" -eq 0 ]; then
    exit 0
  fi
  if [ "$attempt" -ge "$attempts" ] || ! grep -q 'TLOG_CREATE_ENTRY_ERROR' "$log"; then
    exit "$status"
  fi
  echo "publish-with-retry: the transparency log failed (attempt $attempt of $attempts); trying again" >&2
  sleep $((pause * attempt))
  attempt=$((attempt + 1))
done
