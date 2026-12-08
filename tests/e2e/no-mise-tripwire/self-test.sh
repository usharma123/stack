#!/usr/bin/env bash
# Self-test of harness.sh and sentinel.sh, with no Stack binary: fake commands that run mise or
# pitchfork, write provider files or touch the mode-000 directories must fail the tripwire; a
# clean one and a declared fixture pass; the mode-000 directories never outlive a run.
#   tests/e2e/no-mise-tripwire/self-test.sh
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
harness="$here/harness.sh"
root=$(mktemp -d "${TMPDIR:-/tmp}/tripwire-test.XXXXXX") || exit 2
root=$(cd "$root" && pwd -P)
trap 'chmod -R u+rwx "$root" 2>/dev/null; rm -rf "$root"' EXIT
mkdir "$root/tmp"
fake="$root/fake-stack"
printf '#!/bin/sh\necho fake stack "$@"\n' >"$fake"; chmod +x "$fake"
passed=0 failed=0
SECRET_FROM_CALLER=leak; export SECRET_FROM_CALLER

# expect <name> <exit> <stderr regex> <command...>: run the harness on the command.
expect() {
  local name=$1 want=$2 regex=$3; shift 3
  local got out
  out=$(TMPDIR="$root/tmp" "$harness" "$fake" "$@" 2>&1); got=$?
  local why=
  [ "$got" -eq "$want" ] || why="exit $got, wanted $want"
  [ -z "$why" ] && ! printf '%s\n' "$out" | grep -Eq -- "$regex" && why="output does not match /$regex/"
  # No run may leave a directory behind that its owner cannot read.
  [ -z "$why" ] && [ -n "$(find "$root/tmp" -type d ! -perm -u+rx -print 2>/dev/null | head -1)" ] && why="an unreadable directory is left"
  [ -z "$why" ] && [ -n "$(find "$root/tmp" -type d -name locked -print | head -1)" ] && why="a locked directory is left"
  if [ -z "$why" ] && [ "$want" -eq 0 ] && [ -n "$(ls -A "$root/tmp")" ]; then why="a clean run kept its work directory"; fi
  if [ -z "$why" ]; then
    passed=$((passed + 1)); echo "ok   $name"
  else
    failed=$((failed + 1)); echo "FAIL $name: $why"; printf '%s\n' "$out" | sed 's/^/     /'
  fi
  rm -rf "${root:?}/tmp/"*
}

# shellcheck disable=SC2016 # each command string is expanded by the child shell
{
expect 'clean command passes' 0 'tripwire clean' \
  sh -c 'stack compile >/dev/null && test -d "$HOME" && test "$PWD" = "$TRIPWIRE_PROJECT" && touch stack.lock'
expect 'stack on PATH is the given binary' 0 'tripwire clean' \
  sh -c 'test "$(stack x)" = "fake stack x" && test "$STACK_BIN" = "'"$fake"'"'
expect 'caller variables do not leak' 0 'tripwire clean' \
  sh -c 'test -z "${SECRET_FROM_CALLER:-}"'
expect 'mise is logged and fails' 3 'mise	cwd=.*argv=install node@20' \
  sh -c 'mise install node@20 || true'
expect 'pitchfork is logged with its parent' 3 'pitchfork	.*parent=.*sh' \
  sh -c 'pitchfork supervisor start; exit 0'
expect 'sentinel exits 87' 3 'mise was run' \
  sh -c 'mise --version; test $? -eq 87'
expect 'mise.lock under .config/mise fails' 3 'mise or Pitchfork (file|directory) was created: project/\.config/mise' \
  sh -c 'mkdir -p .config/mise && touch .config/mise/mise.lock'
expect 'mise.toml in the project fails' 3 'file was created: project/mise\.toml' \
  sh -c 'touch mise.toml'
expect 'state under HOME fails' 3 'directory was created: home/\.local/state/pitchfork/' \
  sh -c 'mkdir -p "$HOME/.local/state/pitchfork"'
expect 'declared fixture passes' 0 'tripwire clean' \
  sh -c 'echo "[tools]" >.mise.toml && tripwire-fixture .mise.toml'
expect 'changed fixture fails' 3 'declared fixture was changed: project/\.mise\.toml' \
  sh -c 'echo "[tools]" >.mise.toml && tripwire-fixture .mise.toml && echo node >>.mise.toml'
expect 'MISE dirs are unreadable' 0 'tripwire clean' \
  sh -c 'for d in "$MISE_DATA_DIR" "$MISE_CACHE_DIR" "$MISE_CONFIG_DIR" "$MISE_STATE_DIR"; do ls "$d" 2>/dev/null && exit 1; touch "$d/x" 2>/dev/null && exit 1; done; exit 0'
expect 'a chmod of a MISE dir fails' 3 'no longer 000' \
  sh -c 'chmod 700 "$MISE_STATE_DIR"'
expect 'a failing command fails without a trip' 1 'tripwire clean, but the command failed \(exit 4\)' \
  sh -c 'exit 4'
}

out=$("$harness" "$root/missing" true 2>&1); got=$?
if [ "$got" -eq 2 ]; then passed=$((passed + 1)); echo "ok   a missing binary is a usage error"
else failed=$((failed + 1)); echo "FAIL a missing binary: exit $got"; printf '%s\n' "$out"; fi

# The sentinel alone, as a later scenario sees it: one quoted line per run, exit 87.
mkdir "$root/s" && ln -s "$here/sentinel.sh" "$root/s/mise"
(cd "$root/s" && TRIPWIRE_LOG="$root/s/log" ./mise exec -- "a b" 'c	d' 2>/dev/null); got=$?
if [ "$got" -eq 87 ] && [ "$(wc -l <"$root/s/log" | tr -d ' ')" = 1 ] && grep -q "^mise	cwd=.*argv=exec -- a\\\\ b" "$root/s/log"; then
  passed=$((passed + 1)); echo "ok   sentinel logs one quoted line and exits 87"
else
  failed=$((failed + 1)); echo "FAIL sentinel: exit $got"; cat "$root/s/log" 2>/dev/null
fi

echo "$passed passed, $failed failed"
[ "$failed" -eq 0 ]
