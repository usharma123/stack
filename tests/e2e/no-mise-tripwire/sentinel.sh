#!/usr/bin/env bash
# The tripwire's stand-in for `mise` and `pitchfork`. harness.sh does not run this file: it
# generates a copy with an absolute bash in the first line and the log path written into the
# `log=` line, so the sentinel leaves evidence even when the process that runs it has cleared
# its environment. (Run directly, this template logs to $TRIPWIRE_LOG.) Any run is a failure of
# the "Stack needs no mise" promise: it appends one line to the log
#   <name>  cwd=<cwd>  ppid=<pid>  parent=<parent command>  argv=<arguments>
# with every value shell-quoted, says so on stderr (and that it could not log, if so), and exits
# 87 without doing anything else. It uses no command from PATH except an optional `ps`.
log=${TRIPWIRE_LOG:-}
name=${0##*/}
parent=$(ps -o command= -p "$PPID" 2>/dev/null) || parent=unknown
line=$(printf '%s\tcwd=%q\tppid=%s\tparent=%q\targv=' "$name" "$PWD" "$PPID" "$parent")
for arg in "$@"; do line="$line$(printf '%q ' "$arg")"; done
echo "no-mise tripwire: $name was run ($*); Stack must not run mise or pitchfork" >&2
if [ -z "$log" ] || ! printf '%s\n' "$line" 2>/dev/null >>"$log"; then
  echo "no-mise tripwire: $name could not write its log ${log:-(none)}" >&2
fi
exit 87
