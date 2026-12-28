#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
binary="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
shift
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
for variable in $(compgen -e); do
  case "$variable" in
    PATH|TERM|LANG|LC_*|USER|LOGNAME|SHELL|TZ|TMPDIR|STACK_E2E_*) ;;
    SSL_CERT_FILE|SSL_CERT_DIR|http_proxy|https_proxy|no_proxy|HTTP_PROXY|HTTPS_PROXY|NO_PROXY) ;;
    *) unset "$variable" 2>/dev/null || true ;;
  esac
done
export STACK_STATE_DIR="${STACK_E2E_STATE_DIR:-$work/state}" STACK_CACHE_DIR="$work/cache" STACK_DATA_DIR="$work/data"
export GIT_CONFIG_GLOBAL="$work/h/.gitconfig"
export HOME="$work/h" XDG_CONFIG_HOME="$work/h/.config" XDG_CACHE_HOME="$work/h/.cache" \
  XDG_DATA_HOME="$work/h/.local/share" XDG_STATE_HOME="$work/h/.local/state"
export STACK_E2E_EXAMPLES="$root/examples" STACK_E2E_SRV="$work/srv" STACK_E2E_WORK="$work/w" \
  STACK_E2E_TMP="$work/t" STACK_E2E_BIN="$work/bin" STACK_E2E_ASSERT="$root/tests/e2e/assert.sh"
results=${STACK_E2E_RESULTS:-$work/results.jsonl}
cleanup_seconds=${STACK_E2E_CLEANUP_SECONDS:-60}
# shellcheck disable=SC2329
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
# shellcheck disable=SC2329
cleanup() {
  status=$?
  local app
  for app in "$work"/w/*/; do
    [ -f "$app/stack.toml" ] || continue
    bounded "$work/cleanup-down-$(basename "$app").out" "$binary" -C "$app" down --json \
      || if [ $? -eq 124 ]; then status=1; fi
  done
  if [ "$own_work" = true ]; then
    if [ "$status" -eq 0 ] && [ -z "${STACK_E2E_KEEP:-}" ]; then
      chmod -R u+w "$work"
      rm -rf "$work"
    else
      echo "work dir kept: $work" >&2
    fi
  fi
  exit "$status"
}
trap cleanup EXIT
{ "$binary" --version; uname -sm; } >"$work/versions.txt"
cat "$work/versions.txt"
failed=0
for name in "${scenarios[@]}"; do
  if [[ "$name" == 5-* && -z "${STACK_E2E_REGISTRY:-}" ]]; then
    echo "=== $name: SKIPPED (no STACK_E2E_REGISTRY)"
    printf '{"scenario":"%s","result":"skipped","reason":"no OCI registry"}\n' "$name" >>"$results"
    continue
  fi
  if [[ "$gate_role" == lead && " ${STACK_E2E_EXCLUSIVE:-} " == *" $name "* && ! -e "$gate/done" ]]; then
    echo "=== $name: waiting for the other shard to finish"
    until [ -e "$gate/done" ]; do sleep 0.1; done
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
