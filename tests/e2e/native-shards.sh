#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
[ $# -eq 1 ] || { echo 'usage: tests/e2e/native-shards.sh <path-to-stack-binary>' >&2; exit 2; }
binary=$1
native=$root/tests/e2e/native.sh
command -v jq >/dev/null || { echo 'jq is not on PATH' >&2; exit 2; }
command -v perl >/dev/null || { echo 'perl is not on PATH' >&2; exit 2; }
parallel_a=(1-independent-checkouts 11-field-regressions 14-run-logs-cursor 2-wrong-instance
  4-mcp 5-oci 6-configuration-generation)
exclusive=(13-port-isolation 3-leases 7-deleted-project)
shard_a=("${parallel_a[@]}" "${exclusive[@]}")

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
for name in "${shard_a[@]}"; do
  member "$name" ${all[@]+"${all[@]}"} || { echo "shard A's $name is not a scenario file" >&2; exit 2; }
done
shard_b=()
for name in "${all[@]}"; do
  member "$name" "${shard_a[@]}" || shard_b+=("$name")
done
[ ${#shard_b[@]} -gt 0 ] || { echo 'shard B is empty' >&2; exit 2; }

top='' work_a='' work_b='' a_pid='' b_pid='' stopping=''
running() { [ -n "$1" ] && jobs -r -p | grep -qx "$1"; }
request_stop() { if [ -n "$top" ]; then : >"$top/stop"; fi; }
stop() {
  stopping=$1
  echo "native-shards: $1, stopping both shards" >&2
  request_stop
}
finish() {
  local status=$? pid
  trap - INT TERM
  if running "$a_pid" || running "$b_pid"; then
    request_stop
    for pid in "$a_pid" "$b_pid"; do
      if [ -n "$pid" ]; then wait "$pid" 2>/dev/null || true; fi
    done
  fi
  if [ "$status" -eq 0 ] && [ -z "${STACK_E2E_KEEP:-}" ]; then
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

if [ -n "$stopping" ]; then request_stop; fi

start() {
  local label=$1 role=$2 work=$3
  shift 3
  echo "[$label] scenarios: $*"
  STACK_E2E_STATE_DIR="$top/state" STACK_E2E_WORK_DIR="$work" STACK_E2E_RESULTS="$top/$label.jsonl" \
    STACK_E2E_GATE="$top/gate" STACK_E2E_GATE_ROLE="$role" STACK_E2E_EXCLUSIVE="${exclusive[*]}" \
    perl - "$top" "$label" bash "$native" "$binary" "$@" <<'PERL' &
use strict;
use warnings;
use POSIX qw(:sys_wait_h);
my ($top, $label) = splice @ARGV, 0, 2;
my $fifo = "$top/$label.out";
$SIG{CHLD} = "DEFAULT";
my $printer = fork() // die "fork printer: $!\n";
if (!$printer) {
    open STDIN, "<", $fifo or die "read $fifo: $!\n";
    exec "awk", "-v", "prefix=[$label] ", '{ print prefix $0; fflush() }' or die "awk: $!\n";
}
open my $out, ">", $fifo or die "write $fifo: $!\n";
setpgrp(0, 0) or die "setpgrp: $!\n";
my $child = fork() // die "fork shard: $!\n";
if (!$child) {
    open STDIN, "<", "/dev/null" or die "stdin: $!\n";
    open STDOUT, ">&", $out or die "stdout: $!\n";
    open STDERR, ">&", $out or die "stderr: $!\n";
    exec @ARGV or die "exec $ARGV[0]: $!\n";
}
close $out;
# Only the group leader ignores its own TERM. The child inherited the default.
$SIG{TERM} = "IGNORE";
my ($status, $drained, $sent);
until (defined $status && $drained) {
    my $pid = waitpid(-1, WNOHANG);
    next if $pid < 0 && $!{EINTR};
    die "waitpid: $!\n" if $pid < 0;
    if ($pid == $printer) { $drained = 1; next; }
    if ($pid == $child) {
        $status = WIFSIGNALED($?) ? 128 + WTERMSIG($?) : WEXITSTATUS($?);
        # Release A at the end of B, even if its output has yet to drain.
        if ($label eq "B") { open my $done, ">", "$top/gate/done" or die "done: $!\n"; }
        next;
    }
    # TERM can race a fork. Let native.sh run its cleanup, then catch any
    # remaining writers. Group zero always means our own live process group,
    # never a numeric ID that Bash could already have reaped and reused.
    if ((!$sent || defined $status) && -e "$top/stop") {
        kill "TERM", 0;
        $sent = 1;
    }
    select undef, undef, undef, 0.1;
}
exit $status;
PERL
  started=$!
}
start A lead "$work_a" "${shard_a[@]}"
a_pid=$started
start B follow "$work_b" "${shard_b[@]}"
b_pid=$started
while running "$b_pid"; do sleep 0.2; done
: >"$top/gate/done"
while running "$a_pid"; do sleep 0.2; done
a_status=0 b_status=0
wait "$a_pid" || a_status=$?
wait "$b_pid" || b_status=$?
echo "shard A: exit $a_status; shard B: exit $b_status"

results=${STACK_E2E_RESULTS:-$top/results.jsonl}
cat "$top/A.jsonl" "$top/B.jsonl" >>"$results"
names=$(printf '%s\n' "${all[@]}" | jq -R . | jq -cs .)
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
