#!/usr/bin/env bash
# Service and session scenarios on this machine (macOS or Linux) against Stack's own runtime: the
# tools and service releases each scenario's stack.lock pins, installed into an isolated store,
# and Stack's own service supervisor.
#
#   tests/e2e/native.sh <path-to-stack-binary> [scenario ...]
#
# Needs jq, git, perl and network access (the releases are downloaded), and port 5432 free. HOME and XDG directories are isolated in a short
# /tmp directory: Postgres' sockets must fit sun_path (104 bytes on macOS).
# Scenario 5 needs an OCI registry: set STACK_E2E_REGISTRY=host:port, otherwise it is skipped
# and reported as skipped. Results: one line per scenario on stdout and $STACK_E2E_RESULTS.
# STACK_E2E_EVIDENCE can name an existing directory outside the fixture for JSON, JSONL, and .out files.
# On exit every fixture checkout is brought down; STACK_E2E_CLEANUP_SECONDS (default 60) bounds
# each command that does so. One that stalls is stopped, its output shown and kept in the work
# directory, and the run fails.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
binary="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
shift
command -v jq >/dev/null || { echo 'jq is not on PATH' >&2; exit 2; }
if (exec 3<>/dev/tcp/127.0.0.1/5432) 2>/dev/null; then
  echo 'port 5432 is in use; scenario 2 starts its own foreign server there' >&2
  exit 2
fi
work=$(mktemp -d /tmp/se2e.XXXXXX)
work=$(cd "$work" && pwd -P)
mkdir -p "$work/bin" "$work/h" "$work/srv" "$work/w" "$work/t"
ln -s "$binary" "$work/bin/stack"
# Nothing the caller exports reaches Stack but what is named here: a state or data override, or a
# variable another tool reads, would outrank the isolated HOME and XDG directories. That includes
# EXIT cleanup.
for variable in $(compgen -e); do
  case "$variable" in
    PATH|TERM|LANG|LC_*|USER|LOGNAME|SHELL|TZ|TMPDIR|STACK_E2E_*) ;;
    SSL_CERT_FILE|SSL_CERT_DIR|http_proxy|https_proxy|no_proxy|HTTP_PROXY|HTTPS_PROXY|NO_PROXY) ;;
    *) unset "$variable" 2>/dev/null || true ;;
  esac
done
export STACK_STATE_DIR="$work/state" STACK_CACHE_DIR="$work/cache" STACK_DATA_DIR="$work/data"
export GIT_CONFIG_GLOBAL="$work/h/.gitconfig"
export HOME="$work/h" XDG_CONFIG_HOME="$work/h/.config" XDG_CACHE_HOME="$work/h/.cache" \
  XDG_DATA_HOME="$work/h/.local/share" XDG_STATE_HOME="$work/h/.local/state"
export STACK_E2E_EXAMPLES="$root/examples" STACK_E2E_SRV="$work/srv" STACK_E2E_WORK="$work/w" \
  STACK_E2E_TMP="$work/t" STACK_E2E_BIN="$work/bin" STACK_E2E_ASSERT="$root/tests/e2e/assert.sh"
results=${STACK_E2E_RESULTS:-$work/results.jsonl}
cleanup_seconds=${STACK_E2E_CLEANUP_SECONDS:-60}
# bounded OUTPUT COMMAND...: run COMMAND with its output in the file OUTPUT and return its
# status. If it is still running after $cleanup_seconds, stop it (TERM, then KILL two seconds
# later), print the end of OUTPUT and return 124. It signals COMMAND only while this shell has
# not collected its exit, so never a process that took the PID after COMMAND ended.
# shellcheck disable=SC2329 # Invoked by cleanup, below.
running() { jobs -r -p | grep -qx "$1"; }
# shellcheck disable=SC2329
bounded() {
  local output=$1 pid tenths=0
  shift
  "$@" </dev/null >"$output" 2>&1 &
  pid=$!
  while running "$pid"; do
    if [ "$tenths" -ge $((cleanup_seconds * 10)) ]; then
      kill -TERM "$pid" 2>/dev/null || true
      for ((tenths = 0; tenths < 20; tenths++)); do
        running "$pid" || break
        sleep 0.1
      done
      if running "$pid"; then kill -KILL "$pid" 2>/dev/null || true; fi
      wait "$pid" 2>/dev/null || true
      echo "cleanup: still running after ${cleanup_seconds}s, stopped: $*" >&2
      echo "--- $output" >&2
      tail -c 2000 "$output" >&2 || true
      return 124
    fi
    sleep 0.1
    tenths=$((tenths + 1))
  done
  wait "$pid"
}
# shellcheck disable=SC2329 # Invoked by the EXIT trap below.
cleanup() {
  status=$?
  local app
  # A command that fails is ignored, as before; one that stalls fails the run.
  for app in "$work"/w/*/; do
    [ -f "$app/stack.toml" ] || continue
    bounded "$work/cleanup-down-$(basename "$app").out" "$binary" -C "$app" down --json \
      || if [ $? -eq 124 ]; then status=1; fi
  done
  # Stack's store keeps its entries read-only.
  if [ "$status" -eq 0 ] && [ -z "${STACK_E2E_KEEP:-}" ]; then chmod -R u+w "$work"; rm -rf "$work"; else echo "work dir kept: $work" >&2; fi
  exit "$status"
}
trap cleanup EXIT
{ "$binary" --version; uname -sm; } >"$work/versions.txt"
cat "$work/versions.txt"
scenarios=("$@")
if [ ${#scenarios[@]} -eq 0 ]; then
  for t in "$root"/tests/e2e/[0-9]*-*.sh; do scenarios+=("$(basename "$t" .sh)"); done
fi
failed=0
for name in "${scenarios[@]}"; do
  if [[ "$name" == 5-* && -z "${STACK_E2E_REGISTRY:-}" ]]; then
    echo "=== $name: SKIPPED (no STACK_E2E_REGISTRY)"
    printf '{"scenario":"%s","result":"skipped","reason":"no OCI registry"}\n' "$name" >>"$results"
    continue
  fi
  echo "=== $name"
  start=$(date +%s)
  if bash "$root/tests/e2e/$name.sh"; then result=passed; else result=failed; failed=1; fi
  printf '{"scenario":"%s","result":"%s","seconds":%s}\n' "$name" "$result" "$(( $(date +%s) - start ))" >>"$results"
  if [ -n "${STACK_E2E_EVIDENCE:-}" ]; then
    mkdir -p "$STACK_E2E_EVIDENCE/$name"
    for artifact in "$work/t/"*.json "$work/t/"*.jsonl "$work/t/"*.out; do
      [ -f "$artifact" ] || continue
      cp -- "$artifact" "$STACK_E2E_EVIDENCE/$name/"
    done
  fi
  echo "--- $name: $result"
  [ "$result" = passed ] || break
done
exit "$failed"
