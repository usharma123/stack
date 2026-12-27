#!/usr/bin/env bash
set -Eeuo pipefail
: "${STACK_E2E_EXAMPLES:=/examples}" "${STACK_E2E_SRV:=/srv}" "${STACK_E2E_WORK:=$HOME}" "${STACK_E2E_TMP:=/tmp}"
# shellcheck disable=SC2034
EX=$STACK_E2E_EXAMPLES SRV=$STACK_E2E_SRV W=$STACK_E2E_WORK T=$STACK_E2E_TMP \
  E2E_HTTP="$(cd "$(dirname "$0")" && pwd)/loopback_http.py"
export PATH="${STACK_E2E_BIN:-/opt/stack}:$PATH"
git_vars=$(git rev-parse --local-env-vars)
while IFS= read -r git_var; do unset "$git_var"; done <<<"$git_vars"
export GIT_CONFIG_GLOBAL="$T/stack-e2e-gitconfig"

fail() { echo "FAIL: $*" >&2; exit 1; }
assert_json() { jq -e "$1" "$2" >/dev/null || fail "JSON assertion $1 in $2"; }
expect_error() {
  local code="$1" output="$T/expect-error.out"; shift
  if "$@" >"$output"; then fail "expected $code, command succeeded: $*"; fi
  jq -e --arg code "$code" '.ok == false and .error.code == $code' "$output" >/dev/null || fail "expected $code: $(cat "$output")"
}
edit() { perl -pi -e "$1" "$2"; }
recorded_pids() { jq -r '.data.checks[].pid // empty' "$1"; }
checked() { jq -r --arg s "$1" --arg f "$2" '.data.checks[] | select(.service == $s) | .[$f]' "$3"; }
assert_dead() {
  local pid
  for pid in "$@"; do
    if kill -0 "$pid" 2>/dev/null; then fail "process $pid survived"; fi
  done
}

E2E_TRACKED="$T/tracked.$$" E2E_TRACKED_FILES=()
started() {
  local words=()
  read -r -a words <<<"$(ps -o lstart= -p "$1" 2>/dev/null || true)"
  echo "${words[*]+${words[*]}}"
}
record_pid() {
  local pid=${2:-'$$'}
  # shellcheck disable=SC2016
  printf 'echo %s $(ps -o lstart= -p %s) >>%s' "$pid" "$pid" "$1"
}
track() {
  local pid when
  mkdir -p "$E2E_TRACKED"
  for pid in "$@"; do
    when=$(started "$pid")
    if [[ -n "$when" ]]; then echo "$when" >"$E2E_TRACKED/$pid"; fi
  done
}
untrack() {
  local pid
  for pid in "$@"; do rm -f "$E2E_TRACKED/$pid"; done
}
track_pids() { E2E_TRACKED_FILES+=("$@"); }
alive() { [[ -n "$2" && "$(started "$1")" == "$2" ]]; }
halt() {
  local args=() i tenths running
  while (($#)); do
    if alive "$1" "$2"; then
      kill -TERM "$1" 2>/dev/null || true
      args+=("$1" "$2")
    fi
    shift 2
  done
  for ((tenths = 0; tenths < 40; tenths++)); do
    running=0
    for ((i = 0; i < ${#args[@]}; i += 2)); do
      [[ -n "${args[i + 1]}" ]] || continue
      if ! kill -0 "${args[i]}" 2>/dev/null; then args[i + 1]=''; continue; fi
      if ((tenths == 20)); then
        if alive "${args[i]}" "${args[i + 1]}"; then kill -KILL "${args[i]}" 2>/dev/null || true; else args[i + 1]=''; continue; fi
      fi
      running=1
    done
    ((running)) || return 0
    sleep 0.1
  done
}
tracked() { cat "$E2E_TRACKED/$1" 2>/dev/null || true; }
stop_child() {
  local when
  when=$(tracked "$1")
  if [[ -n "$when" ]]; then halt "$1" "$when"; fi
  wait "$1" 2>/dev/null || true
  untrack "$1"
}
stop_tracked() {
  local file pid when targets=()
  for file in "$E2E_TRACKED"/*; do
    [[ -f "$file" ]] || continue
    targets+=("${file##*/}" "$(tracked "${file##*/}")")
  done
  for file in ${E2E_TRACKED_FILES[@]+"${E2E_TRACKED_FILES[@]}"}; do
    [[ -f "$file" ]] || continue
    while read -r pid when || [[ -n "$pid" ]]; do
      if [[ "$pid" =~ ^[0-9]+$ ]]; then targets+=("$pid" "$when"); fi
    done <"$file"
  done
  if ((${#targets[@]})); then halt "${targets[@]}"; fi
  rm -rf "$E2E_TRACKED"
}
trap stop_tracked EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
within() {
  local limit=$1 pid='' tenths=0 status=0
  shift
  if ((BASH_SUBSHELL > 0)); then
    trap 'if [[ -f "$E2E_TRACKED/$pid" ]]; then stop_child "$pid"; fi; exit 130' INT
    trap 'if [[ -f "$E2E_TRACKED/$pid" ]]; then stop_child "$pid"; fi; exit 143' TERM
  fi
  "$@" <&0 &
  pid=$!
  track "$pid"
  while kill -0 "$pid" 2>/dev/null; do
    if ((tenths >= limit * 10)); then
      stop_child "$pid"
      if declare -F diagnose >/dev/null; then diagnose >&2 || true; fi
      fail "still running after ${limit}s, stopped: $*"
    fi
    sleep 0.1
    tenths=$((tenths + 1))
  done
  wait "$pid" || status=$?
  untrack "$pid"
  if ((BASH_SUBSHELL > 0)); then trap - INT TERM; fi
  return "$status"
}
snapshot_processes() {
  perl - "$T" "$@" <<'PERL'
use strict;
use warnings;
use File::Temp qw(tempfile);
use POSIX qw(WNOHANG WIFSIGNALED WTERMSIG WEXITSTATUS _exit);
use Time::HiRes qw(clock_gettime CLOCK_MONOTONIC sleep);

sub now { clock_gettime(CLOCK_MONOTONIC) }
sub unavailable { print STDERR "--- process snapshot unavailable: $_[0]\n"; exit 0 }

my $tmp = shift;
my ($list, $path) = tempfile(DIR => $tmp);
unlink($path) or unavailable("unlink: $!");
$SIG{CHLD} = "DEFAULT";
my $until = now() + 5;
my $child = fork();
defined $child or unavailable("fork: $!");
if (!$child) {
    open STDIN, "<", "/dev/null" or _exit(127);
    open STDOUT, ">&", $list or _exit(127);
    open STDERR, ">", "/dev/null" or _exit(127);
    $ENV{LC_ALL} = "C";
    exec "ps", "-A", "-ww", "-o", "pid=,ppid=,pgid=,sess=,stat=,lstart=,comm=" or _exit(127);
}
while (1) {
    my $got = waitpid($child, WNOHANG);
    if ($got == $child) {
        my $status = $?;
        unavailable("ps ended by signal " . WTERMSIG($status)) if WIFSIGNALED($status);
        unavailable("ps exited " . WEXITSTATUS($status)) if $status;
        last;
    }
    unavailable("waitpid: $!") if $got < 0 && !$!{EINTR};
    if (now() >= $until) {
        # Only a still-unreaped direct child can be signalled. Never start
        # a blocking wait, even after KILL.
        if ($got == 0) {
            kill "KILL", $child;
            my $end = now() + 0.2;
            sleep 0.01 while waitpid($child, WNOHANG) == 0 && now() < $end;
        }
        unavailable("ps exceeded 5s");
    }
    sleep 0.02;
}
seek($list, 0, 0) or unavailable("seek: $!");
my $max = 4 * 1024 * 1024;
my $n = read($list, my $text, $max + 1);
unavailable("ps output missing or too large") unless $n && $n <= $max;

my (%pid, %group, %session, %seen);
for my $file (@ARGV) {
    open my $record, "<", $file or next;
    my $row = <$record> // "";
    next unless $row =~ /^(\d+) (\d+) (\d+) /;
    $pid{$1} = $group{$2} = $group{$3} = 1;
}
my @rows;
for my $line (split /\n/, $text) {
    my @fields = split " ", $line, 11;
    next unless @fields == 11;
    # BSD ps may show session zero, which would match unrelated processes.
    $session{$fields[3]} = 1 if $pid{$fields[0]} && $fields[3] =~ /^[1-9]\d*$/;
    $fields[10] =~ s{.*/}{};
    $fields[10] =~ s/[^[:print:]]/?/g;
    push @rows, \@fields;
}
unavailable("unrecognised ps output") unless @rows;
print STDERR "--- processes (PID PPID PGID SESS STAT STARTED COMM, Z means exited)\n";
$pid{getppid()} = 1;
my $remaining = 60;
for my $f (@rows) {
    next unless $pid{$f->[0]} || $group{$f->[2]} || $session{$f->[3]};
    $seen{$f->[0]} = 1;
    print STDERR substr(join(" ", @$f), 0, 300), "\n" if $remaining-- > 0;
}
for my $p (sort keys %pid) {
    print STDERR "$p: no such process\n" unless $seen{$p};
}
PERL
}

eventually() {
  local limit=$1 what=$2 deadline
  shift 2
  deadline=$(($(date +%s) + limit))
  until "$@"; do
    if (($(date +%s) >= deadline)); then
      if declare -F diagnose >/dev/null; then diagnose >&2 || true; fi
      fail "$what (not within ${limit}s)"
    fi
    sleep 0.1
  done
}

report_failure() {
  local status=$?
  echo "FAIL at line $1: $2" >&2
  local file
  for file in "$T/up-appA.json" "$T/up-appB.json" "$T/old-generation.json" "$T/new-generation.json"; do
    if [[ -f "$file" ]]; then jq -c '.error // empty' "$file" >&2 || true; fi
  done
  return "$status"
}
trap 'report_failure "$LINENO" "$BASH_COMMAND"' ERR
