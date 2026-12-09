#!/usr/bin/env bash
# Service and session scenarios on this machine (macOS or Linux) against real mise and Stack's
# own service supervisor.
#
#   tests/e2e/native.sh <path-to-stack-binary> [scenario ...]
#
# Needs mise and jq on PATH and port 5432 free. HOME and XDG directories are isolated in a short
# /tmp directory: Postgres' sockets must fit sun_path (104 bytes on macOS).
# Scenario 5 needs an OCI registry: set STACK_E2E_REGISTRY=host:port, otherwise it is skipped
# and reported as skipped. Results: one line per scenario on stdout and $STACK_E2E_RESULTS.
# STACK_E2E_EVIDENCE can name an existing directory outside the fixture for JSON, JSONL, and .out files.
# On exit every fixture checkout is brought down; STACK_E2E_CLEANUP_SECONDS (default 60) bounds
# each command that does so. One that stalls is stopped, its output shown and kept in the work
# directory, and the run fails.
#
# tests/e2e/native-shards.sh runs two of these at once, one Stack state between them, and sets:
#   STACK_E2E_STATE_DIR  the shared Stack state directory, instead of one in the work directory;
#   STACK_E2E_WORK_DIR   an existing work directory to use instead of a new one, left in place
#                        (the caller removes it once neither shard can need it);
#   STACK_E2E_GATE       a directory both shards coordinate through, and STACK_E2E_GATE_ROLE:
#                        `lead` runs each scenario named in STACK_E2E_EXCLUSIVE only while the
#                        `follow` shard is between scenarios or finished, and `follow` starts a
#                        scenario only while the lead runs none of those. Port 5432 is then
#                        checked only by the shard that runs scenario 2.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
binary="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
shift
command -v mise >/dev/null || { echo 'mise is not on PATH' >&2; exit 2; }
command -v jq >/dev/null || { echo 'jq is not on PATH' >&2; exit 2; }
scenarios=("$@")
if [ ${#scenarios[@]} -eq 0 ]; then
  for t in "$root"/tests/e2e/[0-9]*-*.sh; do scenarios+=("$(basename "$t" .sh)"); done
fi
gate=${STACK_E2E_GATE:-} gate_role=${STACK_E2E_GATE_ROLE:-}
case "$gate_role" in
  '') [ -z "$gate" ] || { echo 'STACK_E2E_GATE needs STACK_E2E_GATE_ROLE' >&2; exit 2; } ;;
  lead|follow) [ -d "$gate" ] || { echo "STACK_E2E_GATE is not a directory: '$gate'" >&2; exit 2; } ;;
  *) echo "STACK_E2E_GATE_ROLE is lead or follow, not '$gate_role'" >&2; exit 2 ;;
esac
check_5432=true
if [ -n "$gate_role" ]; then
  check_5432=false
  for name in ${scenarios[@]+"${scenarios[@]}"}; do
    if [[ "$name" == 2-* ]]; then check_5432=true; fi
  done
fi
if [ "$check_5432" = true ] && (exec 3<>/dev/tcp/127.0.0.1/5432) 2>/dev/null; then
  echo 'port 5432 is in use; scenario 2 starts its own foreign server there' >&2
  exit 2
fi
if [ -n "${STACK_E2E_WORK_DIR:-}" ]; then
  work=$STACK_E2E_WORK_DIR own_work=false
else
  work=$(mktemp -d /tmp/se2e.XXXXXX) own_work=true
fi
work=$(cd "$work" && pwd -P)
mkdir -p "$work/bin" "$work/h" "$work/srv" "$work/w" "$work/t"
ln -s "$binary" "$work/bin/stack"
# Provider selectors and state overrides outrank HOME/XDG. Never inherit the caller's
# machine-wide Stack registry, or (for services Stack 0.1.23 and earlier started under it) the
# caller's Pitchfork, including during EXIT cleanup.
for variable in $(compgen -e); do
  case "$variable" in
    MISE_*|__MISE*|PITCHFORK_*|GIT_*|STACK_STATE_DIR|STACK_CACHE_DIR) unset "$variable" ;;
  esac
done
export STACK_STATE_DIR="${STACK_E2E_STATE_DIR:-$work/state}" STACK_CACHE_DIR="$work/cache" PITCHFORK_STATE_DIR="$work/pf"
# Stack no longer runs services under Pitchfork; its state stays isolated in case a fixture pins
# it. Pitchfork registers projects in its config directory; name it rather than rely on HOME.
export PITCHFORK_CONFIG_DIR="$work/h/.config/pitchfork"
export MISE_DATA_DIR="$work/mise/data" MISE_CACHE_DIR="$work/mise/cache" \
  MISE_STATE_DIR="$work/mise/state" MISE_CONFIG_DIR="$work/mise/config"
export MISE_GLOBAL_CONFIG_FILE="$work/mise/config/config.toml" \
  MISE_SYSTEM_CONFIG_FILE="$work/mise/config/system.toml" MISE_CEILING_PATHS="$work"
export GIT_CONFIG_GLOBAL="$work/h/.gitconfig"
export HOME="$work/h" XDG_CONFIG_HOME="$work/h/.config" XDG_CACHE_HOME="$work/h/.cache" \
  XDG_DATA_HOME="$work/h/.local/share" XDG_STATE_HOME="$work/h/.local/state"
export STACK_E2E_EXAMPLES="$root/examples" STACK_E2E_SRV="$work/srv" STACK_E2E_WORK="$work/w" \
  STACK_E2E_TMP="$work/t" STACK_E2E_BIN="$work/bin" STACK_E2E_ASSERT="$root/tests/e2e/assert.sh"
export MISE_YES=1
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
# The gate (see the top of this file). The lead marks `hold`, then waits for `idle` (the
# follower is between scenarios) or `done`; the follower removes `idle`, then starts a scenario
# only if it finds no `hold`, else marks `idle` and waits for `hold` to go. Each looks for the
# other's mark only after changing its own, so they never both go ahead.
gate_enter() {
  case "$gate_role" in
    lead)
      case " ${STACK_E2E_EXCLUSIVE:-} " in *" $1 "*) ;; *) return 0 ;; esac
      : >"$gate/hold"
      if [ ! -e "$gate/idle" ] && [ ! -e "$gate/done" ]; then echo "=== $1: waiting for the other shard to pause"; fi
      until [ -e "$gate/idle" ] || [ -e "$gate/done" ]; do sleep 0.1; done ;;
    follow)
      while :; do
        rm -f "$gate/idle"
        [ -e "$gate/hold" ] || break
        : >"$gate/idle"
        echo "=== $1: paused while the other shard runs a scenario alone"
        while [ -e "$gate/hold" ]; do sleep 0.1; done
      done ;;
  esac
}
gate_leave() {
  if [ "$gate_role" = lead ]; then rm -f "$gate/hold"; fi
}
# shellcheck disable=SC2329 # Invoked by the EXIT trap below.
cleanup() {
  status=$?
  local supervisor app lookup
  # From here this shard starts no scenario.
  case "$gate_role" in
    lead) rm -f "$gate/hold" ;;
    follow) : >"$gate/done" ;;
  esac
  # A command that fails is ignored, as before; one that stalls fails the run.
  for app in "$work"/w/*/; do
    [ -f "$app/stack.toml" ] || continue
    bounded "$work/cleanup-down-$(basename "$app").out" "$binary" -C "$app" down --json \
      || if [ $? -eq 124 ]; then status=1; fi
  done
  supervisor=
  for app in "$work"/w/*/; do
    [ -f "$app/stack.toml" ] || continue
    lookup="$work/cleanup-mise-$(basename "$app")"
    # shellcheck disable=SC2016 # The child shell receives these paths as positional arguments.
    if bounded "$lookup.out" bash -c 'cd "$1" && exec mise which pitchfork >"$2"' _ "$app" "$lookup.path"; then
      supervisor=$(cat "$lookup.path")
      break
    elif [ "$?" -eq 124 ]; then
      status=1
    fi
  done
  # Only a fixture that pins Pitchfork has one to stop. Invoke the isolated binary directly with
  # its explicit state directory: `mise exec` would evaluate project env again while choosing
  # the supervisor to stop.
  case "$supervisor" in
    "$work"/*)
      bounded "$work/cleanup-pitchfork.out" env PITCHFORK_STATE_DIR="$work/pf" "$supervisor" supervisor stop \
        || if [ $? -eq 124 ]; then status=1; fi ;;
  esac
  if [ "$own_work" = false ]; then :
  elif [ "$status" -eq 0 ] && [ -z "${STACK_E2E_KEEP:-}" ]; then rm -rf "$work"; else echo "work dir kept: $work" >&2; fi
  exit "$status"
}
trap cleanup EXIT
{ "$binary" --version; mise --version 2>/dev/null | head -1; uname -sm; } >"$work/versions.txt"
cat "$work/versions.txt"
failed=0
for name in "${scenarios[@]}"; do
  if [[ "$name" == 5-* && -z "${STACK_E2E_REGISTRY:-}" ]]; then
    echo "=== $name: SKIPPED (no STACK_E2E_REGISTRY)"
    printf '{"scenario":"%s","result":"skipped","reason":"no OCI registry"}\n' "$name" >>"$results"
    continue
  fi
  gate_enter "$name"
  echo "=== $name"
  start=$(date +%s)
  if bash "$root/tests/e2e/$name.sh"; then result=passed; else result=failed; failed=1; fi
  gate_leave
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
