#!/usr/bin/env bash
# Every tests/e2e/native.sh scenario, as two shards that run at the same time against one Stack
# state, as two worktrees on one machine would.
#
#   tests/e2e/native-shards.sh <path-to-stack-binary>
#
# Each shard is a native.sh of its own: its own work directory (scenario checkouts, bundles,
# temporary files, HOME, Stack's store and cache) and results file. The Stack state
# directory, and with it the one port registry Stack locks, is shared; so is STACK_E2E_EVIDENCE,
# one directory per scenario as native.sh writes it.
#
# Shard A is named below: every scenario that runs `stack gc`, deletes or moves a checkout Stack
# has records of, or counts what Stack reclaims machine-wide. Shard B is every other scenario
# file, so a new scenario lands in B unless it is added to A. Every `stack up` first reclaims any
# session, of any checkout, whose lease expired or whose checkout is gone: the scenarios that
# expect to be the ones to reclaim theirs (EXCLUSIVE) run only while shard B is between
# scenarios (see native.sh's gate). Neither shard's work directory is removed before both end,
# so a checkout of one never looks deleted to the other.
#
# Both shards run to the end whatever the other does; their output is shown prefixed `[A]` or
# `[B]`. Their results are then appended to $STACK_E2E_RESULTS (by default a file in the shared
# directory), and must hold exactly one passing record per scenario file (or native.sh's skip of
# scenario 5 without STACK_E2E_REGISTRY). Fails unless both shards and that check pass. On INT
# or TERM both shards are stopped (TERM to each one's process group), and waited for.
# Everything is removed after a passing run unless STACK_E2E_KEEP is set; otherwise kept and named.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
[ $# -eq 1 ] || { echo 'usage: tests/e2e/native-shards.sh <path-to-stack-binary>' >&2; exit 2; }
binary=$1
native=$root/tests/e2e/native.sh
command -v jq >/dev/null || { echo 'jq is not on PATH' >&2; exit 2; }
command -v perl >/dev/null || { echo 'perl is not on PATH' >&2; exit 2; }
shard_a_names=(1-independent-checkouts 2-wrong-instance 3-leases 4-mcp 5-oci 6-configuration-generation
  7-deleted-project 11-field-regressions 13-port-isolation)
exclusive=(3-leases 7-deleted-project 13-port-isolation)

# member WORD WORD...: whether the first word is one of the others.
member() {
  local word=$1
  shift
  while [ $# -gt 0 ]; do
    [ "$1" = "$word" ] && return 0
    shift
  done
  return 1
}
all=()
for t in "$root"/tests/e2e/[0-9]*-*.sh; do all+=("$(basename "$t" .sh)"); done
for name in "${shard_a_names[@]}"; do
  member "$name" ${all[@]+"${all[@]}"} || { echo "shard A's $name is not a scenario file" >&2; exit 2; }
done
for name in "${exclusive[@]}"; do
  member "$name" "${shard_a_names[@]}" || { echo "exclusive scenario $name is not in shard A" >&2; exit 2; }
done
# Each shard keeps native.sh's own order: scenarios 2-7 use what scenario 1 makes.
shard_a=() shard_b=()
for name in "${all[@]}"; do
  if member "$name" "${shard_a_names[@]}"; then shard_a+=("$name"); else shard_b+=("$name"); fi
done
[ ${#shard_b[@]} -gt 0 ] || { echo 'shard B is empty' >&2; exit 2; }

# Short /tmp names, as native.sh's own: Postgres' sockets must fit sun_path. The state
# directory's path is as long as native.sh's own.
top='' work_a='' work_b='' a_pid='' b_pid='' a_printer='' b_printer='' stopping=''
running() { [ -n "$1" ] && jobs -r -p | grep -qx "$1"; }
# signal_shards SIGNAL: to each shard still running, and to everything in its process group.
signal_shards() {
  local pid
  for pid in "$a_pid" "$b_pid"; do
    running "$pid" || continue
    kill "-$1" -- "-$pid" 2>/dev/null || kill "-$1" "$pid" 2>/dev/null || true
  done
}
stop() {
  stopping=$1
  echo "native-shards: $1, stopping both shards" >&2
  signal_shards TERM
}
finish() {
  local status=$? pid
  trap - INT TERM
  # Never remove anything a shard may still use.
  if running "$a_pid" || running "$b_pid"; then
    signal_shards TERM
    for pid in "$a_pid" "$b_pid" "$a_printer" "$b_printer"; do
      if [ -n "$pid" ]; then wait "$pid" 2>/dev/null || true; fi
    done
  fi
  if [ "$status" -eq 0 ] && [ -z "${STACK_E2E_KEEP:-}" ]; then
    # The native store seals its directories read-only.
    for dir in "$work_a" "$work_b"; do
      if [ -n "$dir" ]; then chmod -R u+w "$dir"; fi
    done
    rm -rf "$top" "$work_a" "$work_b"
  elif [ -n "$top" ]; then
    echo "kept: shared state and results $top; shard A $work_a; shard B $work_b" >&2
  fi
  exit "$status"
}
trap finish EXIT
trap 'stop INT' INT
trap 'stop TERM' TERM
top=$(mktemp -d /tmp/se2s.XXXXXX)
top=$(cd "$top" && pwd -P)
work_a=$(mktemp -d /tmp/se2e.XXXXXX)
work_b=$(mktemp -d /tmp/se2e.XXXXXX)
mkdir "$top/state" "$top/gate"
mkfifo "$top/A.out" "$top/B.out"
: >"$top/A.jsonl"
: >"$top/B.jsonl"

# start LABEL ROLE WORK SCENARIO...: one native.sh in a process group of its own, its output
# prefixed with LABEL; sets started (its PID) and printer (the prefixer's).
start() {
  local label=$1 role=$2 work=$3
  shift 3
  echo "[$label] scenarios: $*"
  awk -v prefix="[$label] " '{ print prefix $0; fflush() }' <"$top/$label.out" &
  printer=$!
  STACK_E2E_STATE_DIR="$top/state" STACK_E2E_WORK_DIR="$work" STACK_E2E_RESULTS="$top/$label.jsonl" \
    STACK_E2E_GATE="$top/gate" STACK_E2E_GATE_ROLE="$role" STACK_E2E_EXCLUSIVE="${exclusive[*]}" \
    perl -e 'setpgrp(0, 0) or die "setpgrp: $!\n"; exec @ARGV or die "exec $ARGV[0]: $!\n"' \
    bash "$native" "$binary" "$@" </dev/null >"$top/$label.out" 2>&1 &
  started=$!
}
start A lead "$work_a" "${shard_a[@]}"
a_pid=$started a_printer=$printer
start B follow "$work_b" "${shard_b[@]}"
b_pid=$started b_printer=$printer
# Until both end. A shard that ended without its own cleanup (killed) must not hold the other.
a_ended=false b_ended=false
while :; do
  if [ "$a_ended" = false ] && ! running "$a_pid"; then a_ended=true; rm -f "$top/gate/hold"; fi
  if [ "$b_ended" = false ] && ! running "$b_pid"; then b_ended=true; : >"$top/gate/done"; fi
  if [ "$a_ended" = true ] && [ "$b_ended" = true ]; then break; fi
  sleep 0.2
done
a_status=0 b_status=0
wait "$a_pid" || a_status=$?
wait "$b_pid" || b_status=$?
wait "$a_printer" || true
wait "$b_printer" || true
echo "shard A: exit $a_status; shard B: exit $b_status"

results=${STACK_E2E_RESULTS:-$top/results.jsonl}
cat "$top/A.jsonl" "$top/B.jsonl" >>"$results"
names=$(printf '%s\n' "${all[@]}" | jq -R . | jq -cs .)
# One problem per line: a line that is not one JSON value, a scenario with no record or more
# than one, and a record that is not native.sh's for a passing (or allowed skipped) scenario.
problems=$(cat "$top/A.jsonl" "$top/B.jsonl" | jq -R -s -r --argjson names "$names" --arg registry "${STACK_E2E_REGISTRY:-}" '
  def passing($n): . == {scenario: $n, result: "passed", seconds: .seconds} and (.seconds | type == "number");
  def skipped($n): . == {scenario: $n, result: "skipped", reason: "no OCI registry"} and ($n | startswith("5-")) and $registry == "";
  [split("\n")[] | select(length > 0) | . as $line | try {value: fromjson} catch {line: $line}] as $lines
  | [$lines[] | select(has("value")) | .value] as $records
  | ($lines[] | select(has("line")) | "not one JSON value: \(.line)"),
    ($names[] as $n | [$records[] | select(type == "object" and .scenario == $n)] | length as $count
      | if $count == 0 then "\($n): no result" elif $count > 1 then "\($n): \($count) results" else empty end),
    ($records[] | . as $r
      | if type == "object" and (.scenario | type) == "string" and any($names[]; . == $r.scenario) then
          if passing($r.scenario) or skipped($r.scenario) then empty else "\($r.scenario): \(tojson)" end
        else "not a scenario of tests/e2e: \(tojson)" end)
')
complete=true
if [ -n "$problems" ]; then
  complete=false
  echo 'the shards did not report every scenario passing exactly once:' >&2
  printf '%s\n' "$problems" | sed 's/^/  /' >&2
fi
if [ -n "$stopping" ]; then echo "native-shards: stopped by $stopping" >&2; fi
[ "$a_status" -eq 0 ] && [ "$b_status" -eq 0 ] && [ "$complete" = true ] && [ -z "$stopping" ]
