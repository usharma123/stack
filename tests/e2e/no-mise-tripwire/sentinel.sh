#!/usr/bin/env bash
# The tripwire's stand-in for `mise` and `pitchfork`: harness.sh puts this script first on PATH
# under both names. Any run of it is a failure of the "Stack needs no mise" promise, so it
# appends one line to $TRIPWIRE_LOG (when set)
#   <name>  cwd=<cwd>  ppid=<pid>  parent=<parent command>  argv=<arguments>
# with every value shell-quoted, says so on stderr, and exits 87 without doing anything else.
name=$(basename "$0")
parent=$(ps -o command= -p "$PPID" 2>/dev/null) || parent=unknown
line=$(printf '%s\tcwd=%q\tppid=%s\tparent=%q\targv=' "$name" "$PWD" "$PPID" "$parent")
for arg in "$@"; do line="$line$(printf '%q ' "$arg")"; done
[ -z "${TRIPWIRE_LOG:-}" ] || printf '%s\n' "$line" >>"$TRIPWIRE_LOG"
echo "no-mise tripwire: $name was run ($*); Stack must not run mise or pitchfork" >&2
exit 87
