#!/usr/bin/env bash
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
