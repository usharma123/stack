#!/usr/bin/env bash
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
calls=${STACK_E2E_CALL_SECONDS:-30} setup=${STACK_E2E_SETUP_SECONDS:-600} warmup=${STACK_E2E_WARMUP_SECONDS:-120}
command -v perl >/dev/null 2>&1 || fail "scenario 16 needs perl on PATH to start its secondary-group worker"
mkdir -p "$W/appU"
cd "$W/appU" || exit 1
git init -q
cat >stack.toml <<TOML
[tasks.probe]
run = '''
trap "" TERM
my_pgid=\$(ps -o pgid= -p \$\$ | tr -d ' ')
parent_pgid=\$(ps -o pgid= -p \$PPID | tr -d ' ')
my_start=\$(ps -o lstart= -p \$\$ | xargs)
printf '%s %s %s %s\n' "\$\$" "\$my_pgid" "\$parent_pgid" "\$my_start" >"$T/deadline-\$PROBE.proc.tmp"
mv "$T/deadline-\$PROBE.proc.tmp" "$T/deadline-\$PROBE.proc"
perl -e 'setpgrp(0, 0); \$SIG{TERM} = "IGNORE"; exec @ARGV' sh -c '
  trap "" TERM
  w_pgid=\$(ps -o pgid= -p \$\$ | tr -d " ")
  w_start=\$(ps -o lstart= -p \$\$ | xargs)
  printf "%s %s %s %s\n" "\$\$" "\$w_pgid" "\$1" "\$w_start" >"\$2.tmp"
  mv "\$2.tmp" "\$2"
  echo began-worker >>"\$3"
  sleep 8
  echo finished-worker >>"\$3"
' sh "\$my_pgid" "$T/deadline-\$PROBE.worker.proc" "$T/deadline-\$PROBE" >/dev/null 2>&1 &
# Bounded: a worker that never publishes its record ends the task with a diagnostic.
tries=0
until [ -s "$T/deadline-\$PROBE.worker.proc" ]; do
  tries=\$((tries + 1))
  if [ "\$tries" -gt 200 ]; then echo "the secondary-group worker never recorded itself" >&2; exit 1; fi
  sleep 0.05
done
echo began >>"$T/deadline-\$PROBE"
sleep 8
echo finished >>"$T/deadline-\$PROBE"
'''

[tasks.warm]
run = 'true'
TOML

log_call() {
  local log=$1
  shift
  exec "$@" >"$log" 2>&1
}
finish_deadline() {
  local status=$? file
  trap - EXIT ERR
  if ((status != 0)); then
    set +e
    snapshot_processes "$T"/deadline-*.proc
    for file in "$T"/deadline-*; do
      [[ -f "$file" ]] || continue
      printf -- '--- %s\n' "$file" >&2
      tail -c 2000 "$file" >&2
      printf '\n' >&2
    done
  fi
  stop_tracked
  exit "$status"
}
trap finish_deadline EXIT
within "$setup" stack compile >/dev/null
within "$warmup" log_call "$T/deadline-warm.out" stack run warm || {
  status=$?
  echo "FAIL: warm-up exited $status" >&2
  exit "$status"
}

pid_runs() {
  local pid="$1" when="$2" stat rest words=()
  read -r -a words <<<"$(ps -o stat=,lstart= -p "$pid" 2>/dev/null || true)"
  if [[ -n "${words[1]+x}" ]]; then
    stat="${words[0]}"
    rest="${words[*]:1}"
    if [[ "$rest" == "$when" && "${stat:0:1}" != Z ]]; then return 0; fi
  fi
  return 1
}
pid_gone() { ! pid_runs "$1" "$2"; }
cut_short() {
  local name="$1" proc_file="$T/deadline-$1.proc" worker_file="$T/deadline-$1.worker.proc"
  local pid pgid parent_pgid when wpid wpgid wparent wwhen
  grep -qx began "$T/deadline-$name" || fail "$name: the task never began"
  grep -qx began-worker "$T/deadline-$name" || fail "$name: the secondary-group worker never began"
  [[ -s "$proc_file" ]] || fail "$name: task did not record process metadata"
  [[ -s "$worker_file" ]] || fail "$name: secondary-group worker did not record process metadata"
  read -r pid pgid parent_pgid when <"$proc_file"
  read -r wpid wpgid wparent wwhen <"$worker_file"
  [[ "$pid" =~ ^[0-9]+$ && "$pgid" =~ ^[0-9]+$ && "$parent_pgid" =~ ^[0-9]+$ && -n "$when" ]] \
    || fail "$name: incomplete task metadata: $(cat "$proc_file")"
  [[ "$wpid" =~ ^[0-9]+$ && "$wpgid" =~ ^[0-9]+$ && "$wparent" =~ ^[0-9]+$ && -n "$wwhen" ]] \
    || fail "$name: incomplete worker metadata: $(cat "$worker_file")"
  [[ "$wpgid" == "$wpid" && "$wpgid" != "$pgid" && "$wpgid" != "$parent_pgid" ]] \
    || fail "$name: worker did not move to a secondary process group (wpid=$wpid wpgid=$wpgid task_pgid=$pgid parent_pgid=$parent_pgid)"
  eventually 2 "$name: the task is gone once the call returned" pid_gone "$pid" "$when"
  eventually 2 "$name: the secondary-group worker is gone once the call returned" pid_gone "$wpid" "$wwhen"
}

echo 'stack run --timeout ends the task with the call'
status=0
PROBE=plain within "$calls" log_call "$T/deadline-plain.out" stack run --timeout 3s probe || status=$?
[[ "$status" == 124 ]] || fail "plain: exit $status"
grep -q 'session cleanup confirmed' "$T/deadline-plain.out" || fail "plain: expected confirmed cleanup diagnostic"
cut_short plain

echo 'stack run --json --timeout ends the task with the call'
status=0
PROBE=json within "$calls" stack run --json --timeout 3s probe >"$T/deadline-json.out" || status=$?
[[ "$status" == 124 ]] || fail "json: exit $status"
assert_json '.error.code == "timed_out" and .error.details[0].timed_out == true and .error.details[0].cleanup.status == "confirmed"' "$T/deadline-json.out"
cut_short json

echo 'MCP stack_run with a timeout ends the task with the call'
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  jq -nc --arg dir "$W/appU" '{jsonrpc: "2.0", id: 2, method: "tools/call", params: {name: "stack_run", arguments: {dir: $dir, task: "probe", timeout_secs: 3}}}'
} | PROBE=mcp within "$calls" stack mcp >"$T/deadline-mcp.out"
jq -se 'map(select(.id == 2)) | length == 1 and .[0].result.structuredContent.error.code == "timed_out" and .[0].result.structuredContent.error.details[0].cleanup.status == "confirmed"' "$T/deadline-mcp.out" >/dev/null \
  || fail "mcp: expected one timed_out response with confirmed cleanup"
cut_short mcp

echo 'No task finished after its deadline'
sleep 7
for name in plain json mcp; do
  ! grep -qx finished "$T/deadline-$name" || fail "$name: the task finished its work after the deadline"
  ! grep -qx finished-worker "$T/deadline-$name" || fail "$name: the secondary-group worker finished its work after the deadline"
done
