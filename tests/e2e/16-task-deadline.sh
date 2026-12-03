#!/usr/bin/env bash
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
# A task cut short at its deadline does nothing more. `mise run` gives each task a process
# group of its own, so killing the group Stack started ends mise and misses the task, which
# then finishes its work after Stack reported it killed. Judged by what the task does, not by
# what Stack reports: through `stack run`, `stack run --json` and MCP `stack_run`, a task that
# also ignores SIGTERM is gone when the call returns and never writes its last line.
# STACK_E2E_CALL_SECONDS (default 30) bounds each of the three deadline calls,
# STACK_E2E_WARMUP_SECONDS (default 120) the one warm-up call before them, and
# STACK_E2E_SETUP_SECONDS (default 600) the compile. The warm-up runs a task that exits at once,
# so the first deadline call does not also pay a fresh machine's one-off start-up costs (the first
# mise invocation, Stack's first run in the checkout). It proves nothing about deadlines.
calls=${STACK_E2E_CALL_SECONDS:-30} warmup=${STACK_E2E_WARMUP_SECONDS:-120}
setup=${STACK_E2E_SETUP_SECONDS:-600}
# The secondary-group worker is started through Perl.
command -v perl >/dev/null 2>&1 || fail "scenario 16 needs perl on PATH to start its secondary-group worker"
mkdir -p "$W/appD"
cd "$W/appD" || exit 1
git init -q
# The task records its shell and a secondary-group worker (PID, PGID, parent PGID and start time)
# so secondary-group session sweeping is proven on every mise release (both releases where mise
# itself places each task in a new process group and newer releases that keep a single task in
# mise's group). Each ignores SIGTERM, says it began, and eight seconds later — well after the
# three-second deadline — would write `finished`. They are not tracked for teardown by PID: a
# recorded PID can be reused before it is signalled, and each ends by itself within eight
# seconds. The start times they record serve only the liveness checks below.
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
within "$setup" stack compile >/dev/null
# What a failure needs to tell a task still running from a secondary-group worker that survived,
# a zombie not yet reaped, or a slow start: for each probe's recorded shell and worker (and up to
# six of the shell's ancestors) PID, PPID, PGID, session, state, start time and command, then
# every process in their process groups or session. The same `ps` keywords work with procps and
# BSD `ps`; BSD `ps` reports session 0, which is then not matched. Read-only: nothing is signalled
# but the script's own `ps`, stopped if it has not finished within 5 seconds; a `ps` that fails or
# is stopped leaves `snapshot unavailable` instead of the listing. One `ps -ww` listing is
# collected whole; what is printed is bounded (300 characters a row, at most 12 + 40 rows a
# probe). `within` and `eventually` call `diagnose` the moment they fail, and the EXIT trap on any
# other failure; the first snapshot is kept in a file, and the EXIT trap prints it after the
# marker files on the scenario's own stderr, kept on descriptor 9: a `fail` inside a call whose
# output goes to a file exits with that redirection still in place, for the trap too. Stack and
# what it starts never get descriptor 9 (`without_fd9`), so a process that outlives a failed
# probe cannot hold the runner's stderr open through it.
ps_fields=pid=,ppid=,pgid=,sess=,stat=,lstart=,command=
exec 9>&2
# without_fd9 COMMAND...: COMMAND, in place of this (sub)shell, with descriptor 9 closed.
without_fd9() { exec "$@" 9>&-; }
diagnose() {
  [[ -e "$T/deadline.ps" ]] && return 0
  snapshot_processes >"$T/deadline.ps" 2>&1 || true
  return 0
}
# list_processes FILE: write the process listing to FILE, or print why there is none. It always
# succeeds: bash 3.2 runs the ERR trap for a failing return inside a command substitution.
list_processes() {
  local file=$1 pid tenths=0 status=0 why
  ps -A -ww -o "$ps_fields" >"$file" 2>"$file.err" 9>&- &
  pid=$!
  while kill -0 "$pid" 2>/dev/null; do
    if ((tenths >= 50)); then
      kill -KILL "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
      echo 'ps still running after 5s, stopped'
      return 0
    fi
    sleep 0.1
    tenths=$((tenths + 1))
  done
  wait "$pid" || status=$?
  if ((status != 0)); then
    why=$(head -c 200 "$file.err" 2>/dev/null | tr '\n' ' ' || true)
    echo "ps exited $status: ${why% }"
  fi
  return 0
}
snapshot_processes() {
  local name snapshot why pid pgid parent_pgid when wpid wpgid wparent wwhen ancestor i pids groups
  why=$(list_processes "$T/deadline.ps.list")
  if [[ -n "$why" ]]; then
    echo "--- processes at $(date): snapshot unavailable ($why)"
    return 0
  fi
  snapshot=$(cat "$T/deadline.ps.list")
  echo "--- processes at $(date) (PID PPID PGID SESS STAT STARTED COMMAND; STAT Z: exited, not yet reaped)"
  for name in plain json mcp; do
    pid='' pgid='' parent_pgid='' wpid='' wpgid=''
    if [[ -s "$T/deadline-$name.proc" ]]; then read -r pid pgid parent_pgid when <"$T/deadline-$name.proc" || true; fi
    if [[ -s "$T/deadline-$name.worker.proc" ]]; then read -r wpid wpgid wparent wwhen <"$T/deadline-$name.worker.proc" || true; fi
    [[ -n "$pid$wpid" ]] || continue
    echo "-- $name: shell $pid (pgid $pgid, parent pgid $parent_pgid), worker $wpid (pgid $wpgid)"
    for i in "$pid" "$wpid"; do
      [[ -n "$i" ]] || continue
      awk -v p="$i" '$1 == p { found = 1 } END { exit !found }' <<<"$snapshot" || echo "   $i: no such process"
    done
    # The recorded shell and its ancestors, then the worker.
    pids=" $wpid " ancestor=$pid
    for ((i = 0; i < 7; i++)); do
      [[ "$ancestor" =~ ^[0-9]+$ && "$ancestor" != 0 && "$pids" != *" $ancestor "* ]] || break
      pids+="$ancestor "
      ancestor=$(awk -v p="$ancestor" '$1 == p { print $2; exit }' <<<"$snapshot" || true)
    done
    groups=" $pgid $parent_pgid $wpgid "
    awk -v pids="$pids" '{ if (index(pids, " " $1 " ")) print "   " $0 }' <<<"$snapshot" | cut -c 1-300 | head -n 12 || true
    echo '   in their process groups or session:'
    awk -v groups="$groups" -v pids="$pids" '
      { sess = $4 }
      index(pids, " " $1 " ") { if (sess != 0) sessions[sess] = 1 }
      { line[NR] = $0; group[NR] = $3; session[NR] = sess }
      END {
        for (n = 1; n <= NR; n++)
          if (index(groups, " " group[n] " ") || (session[n] != 0 && session[n] in sessions)) print "   " line[n]
      }' <<<"$snapshot" | cut -c 1-300 | head -n 40 || true
  done
}
# On failure: the marker files and each call's output as they are now, then the snapshot taken
# when the failure was found (or now, for a failure that did not pass through `diagnose`).
on_exit() {
  local status=$? file
  if ((status != 0)); then
    {
      diagnose
      for file in "$T"/deadline-* "$T/warmup.out"; do
        [[ -f "$file" ]] && printf -- '--- %s\n%s\n' "$file" "$(tail -c 2000 "$file")"
      done
      cat "$T/deadline.ps" 2>/dev/null
    } >&9 || true
  fi
  stop_tracked
}
trap on_exit EXIT
# Whether a process recorded for a probe is still running. Zombies have exited and cannot write
# the final marker, so a container whose PID 1 delays reaping must not fail this check.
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
# cut_short NAME: both the task shell and its secondary-group worker began, recorded valid
# PID/PGID/lstart metadata proving the worker actually moved to a secondary process group
# (worker_pgid != task_pgid and worker_pgid != parent_pgid), and are no longer running.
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

echo 'Warm-up: a first stack run that is not a probe'
within "$warmup" without_fd9 stack run warm >"$T/warmup.out" 2>&1 || fail "warm-up: $(cat "$T/warmup.out")"

echo 'stack run --timeout ends the task with the call'
status=0
PROBE=plain within "$calls" without_fd9 stack run --timeout 3s probe >"$T/deadline-plain.out" 2>&1 || status=$?
[[ "$status" == 124 ]] || fail "plain: exit $status: $(cat "$T/deadline-plain.out")"
grep -q 'session cleanup confirmed' "$T/deadline-plain.out" || fail "plain: expected confirmed cleanup diagnostic: $(cat "$T/deadline-plain.out")"
cut_short plain

echo 'stack run --json --timeout ends the task with the call'
status=0
PROBE=json within "$calls" without_fd9 stack run --json --timeout 3s probe >"$T/deadline-json.out" || status=$?
[[ "$status" == 124 ]] || fail "json: exit $status: $(cat "$T/deadline-json.out")"
assert_json '.error.code == "timed_out" and .error.details[0].timed_out == true and .error.details[0].cleanup.status == "confirmed"' "$T/deadline-json.out"
cut_short json

echo 'MCP stack_run with a timeout ends the task with the call'
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  jq -nc --arg dir "$W/appD" '{jsonrpc: "2.0", id: 2, method: "tools/call", params: {name: "stack_run", arguments: {dir: $dir, task: "probe", timeout_secs: 3}}}'
} | PROBE=mcp within "$calls" without_fd9 stack mcp >"$T/deadline-mcp.out"
jq -se 'map(select(.id == 2)) | length == 1 and .[0].result.structuredContent.error.code == "timed_out" and .[0].result.structuredContent.error.details[0].cleanup.status == "confirmed"' "$T/deadline-mcp.out" >/dev/null \
  || fail "mcp: $(cat "$T/deadline-mcp.out")"
cut_short mcp

echo 'No task finished after its deadline'
# Longer than a task that was left running would need to write its last line.
sleep 7
for name in plain json mcp; do
  ! grep -qx finished "$T/deadline-$name" || fail "$name: the task finished its work after the deadline"
  ! grep -qx finished-worker "$T/deadline-$name" || fail "$name: the secondary-group worker finished its work after the deadline"
done
