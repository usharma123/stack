#!/usr/bin/env bash
# The no-mise tripwire: run a command (a scenario script, usually) against a Stack binary on a
# machine where mise cannot be used, and fail if Stack tried to.
#   tests/e2e/no-mise-tripwire/harness.sh <stack-binary> <command> [args...]
# The command runs with a clean environment (only PATH, TMPDIR, LANG/LC_ALL and TERM are kept
# from the caller) in which:
# - HOME, XDG_{CONFIG,DATA,STATE,CACHE}_HOME and STACK_{STATE,DATA,CACHE}_DIR are new, empty
#   directories under one work directory;
# - `mise` and `pitchfork` (sentinel.sh) come first on PATH, with `stack` (the binary) and
#   `tripwire-fixture` beside them;
# - MISE_DATA_DIR, MISE_CACHE_DIR, MISE_CONFIG_DIR and MISE_STATE_DIR name directories with
#   mode 000;
# - the working directory is $TRIPWIRE_PROJECT, an empty directory; STACK_BIN names the binary
#   and TRIPWIRE_WORK the work directory.
# The run fails (exit 3) when a sentinel was run, when a mise or Pitchfork file or directory
# (any name containing "mise" or "pitchfork": mise.toml, .mise.toml, mise.lock,
# .config/mise/**, pitchfork.toml, ...) exists afterwards under the work directory, or when a
# mode-000 directory was changed. A file the command planted on purpose (a `.mise.toml` for
# `stack init --detect`, say) is declared with `tripwire-fixture <path>...` and allowed while
# its content is unchanged. It exits 1 when the command failed and the tripwire is clean, 2 on
# bad arguments, 0 otherwise. The mode-000 directories are always restored and removed; the work
# directory is removed after a clean run and kept, with its path printed, after a failed one.
# Runs as a non-root user (root ignores mode 000). macOS (bash 3.2, BSD) and Linux (GNU).
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
[ $# -ge 2 ] || { sed -n '4p' "$0" | sed 's/^# /usage: /' >&2; exit 2; }
binary=$1; shift
case "$binary" in /*) ;; *) binary="$PWD/$binary" ;; esac
[ -f "$binary" ] && [ -x "$binary" ] || { echo "$binary is not an executable file" >&2; exit 2; }
[ "$(id -u)" -ne 0 ] || echo "warning: running as root, so mode 000 does not stop reads" >&2

work=$(mktemp -d "${TMPDIR:-/tmp}/stack-tripwire.XXXXXX") || exit 2
work=$(cd "$work" && pwd -P)
bin="$work/bin" locked="$work/locked" home="$work/home" project="$work/project"
log="$work/sentinel.log" fixtures="$work/fixtures"
locked_dirs="data cache config state"
restore() {
  # Undo mode 000 before anything else, so nothing is left behind unreadable.
  for d in $locked_dirs; do [ ! -d "$locked/$d" ] || chmod 700 "$locked/$d"; done
  rm -rf "$locked"
}
trap restore EXIT
trap 'exit 130' INT TERM

mkdir -p "$bin" "$home/.config" "$home/.local/share" "$home/.local/state" "$home/.cache" \
  "$work/stack/state" "$work/stack/data" "$work/stack/cache" "$project" || exit 2
: >"$log"; : >"$fixtures"
ln -s "$here/sentinel.sh" "$bin/mise"
ln -s "$here/sentinel.sh" "$bin/pitchfork"
ln -s "$binary" "$bin/stack"
cat >"$bin/tripwire-fixture" <<'EOF'
#!/bin/sh
# Declare files the scenario planted on purpose: path and checksum, checked after the run.
for f in "$@"; do
  case "$f" in /*) p=$f ;; *) p="$PWD/$f" ;; esac
  sum=$(cksum <"$p") || exit 1
  printf '%s\t%s\n' "$sum" "$p" >>"$TRIPWIRE_FIXTURES"
done
EOF
chmod +x "$bin/tripwire-fixture"
for d in $locked_dirs; do mkdir -p "$locked/$d" && chmod 000 "$locked/$d" || exit 2; done

# The command's own status is kept; the tripwire's checks decide the rest.
(
  cd "$project" || exit 2
  exec env -i \
    PATH="$bin:$PATH" TMPDIR="${TMPDIR:-/tmp}" LANG="${LANG:-C}" LC_ALL="${LC_ALL:-}" TERM="${TERM:-dumb}" \
    HOME="$home" USER="$(id -un)" \
    XDG_CONFIG_HOME="$home/.config" XDG_DATA_HOME="$home/.local/share" \
    XDG_STATE_HOME="$home/.local/state" XDG_CACHE_HOME="$home/.cache" \
    STACK_STATE_DIR="$work/stack/state" STACK_DATA_DIR="$work/stack/data" STACK_CACHE_DIR="$work/stack/cache" \
    MISE_DATA_DIR="$locked/data" MISE_CACHE_DIR="$locked/cache" \
    MISE_CONFIG_DIR="$locked/config" MISE_STATE_DIR="$locked/state" \
    TRIPWIRE_LOG="$log" TRIPWIRE_FIXTURES="$fixtures" TRIPWIRE_WORK="$work" TRIPWIRE_PROJECT="$project" \
    STACK_BIN="$binary" \
    "$@"
)
status=$?

failed=0
fail() { echo "no-mise tripwire: $*" >&2; failed=1; }
if [ -s "$log" ]; then
  fail "mise or pitchfork was run:"
  sed 's/^/  /' "$log" >&2
fi
for d in $locked_dirs; do
  # ls, not find: BSD find reports an error instead of testing a directory it cannot read.
  # shellcheck disable=SC2012
  mode=$(ls -ld "$locked/$d" | cut -c1-10)
  [ "$mode" = d--------- ] || fail "the mode of $locked/$d is no longer 000 ($mode)"
  chmod 700 "$locked/$d"
  [ -z "$(ls -A "$locked/$d")" ] || fail "something was written into $locked/$d"
done
# Every mise or Pitchfork name under the work directory, the sentinels and the mode-000
# directories aside, unless it is a declared fixture whose content has not changed.
found=$(find "$work" \( -path "$bin" -o -path "$locked" -o -path "$log" -o -path "$fixtures" \) -prune -o -print \
  | awk -F/ 'tolower($NF) ~ /mise|pitchfork/')
if [ -n "$found" ]; then
  while IFS= read -r path; do
    declared=$(awk -F'\t' -v p="$path" '$2 == p { print $1 }' "$fixtures" | tail -1)
    if [ -n "$declared" ] && [ -f "$path" ] && [ "$(cksum <"$path")" = "$declared" ]; then continue; fi
    if [ -d "$path" ]; then
      fail "a mise or Pitchfork directory was created: ${path#"$work"/}/"
    elif [ -n "$declared" ]; then
      fail "a declared fixture was changed: ${path#"$work"/}"
    else
      fail "a mise or Pitchfork file was created: ${path#"$work"/}"
    fi
  done <<EOF
$found
EOF
fi

restore
if [ "$failed" -ne 0 ]; then
  echo "no-mise tripwire failed (command exit $status); work directory kept: $work" >&2
  exit 3
fi
if [ "$status" -ne 0 ]; then
  echo "no-mise tripwire clean, but the command failed (exit $status); work directory kept: $work" >&2
  exit 1
fi
rm -rf "$work"
echo "no-mise tripwire clean"
exit 0
