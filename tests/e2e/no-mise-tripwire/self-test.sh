#!/usr/bin/env bash
# Self-test of harness.sh and sentinel.sh, with no Stack binary: fake commands that run mise or
# pitchfork, write provider files, touch or replace the mode-000 directories, hide part of the
# tree or clear their environment must fail the tripwire; clean ones and declared fixtures pass;
# a mise on the built PATH is refused; a signal is passed on and cleaned up after.
#   tests/e2e/no-mise-tripwire/self-test.sh
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
harness="$here/harness.sh"
root=$(mktemp -d "${TMPDIR:-/tmp}/tripwire-test.XXXXXX") || exit 2
root=$(cd "$root" && pwd -P)

# Device ID of a path, GNU or BSD stat.
devof() { stat -c %d -- "$1" 2>/dev/null || stat -f %d -- "$1" 2>/dev/null; }
# Detach every disk image the mount test attached below the test root, and confirm each is
# gone (the mount point's device is its parent's again). Prints and fails for any that stays.
detach_images() {
  local m ok=0
  for m in "$root"/tmp/*/project/cache\ on\ disk; do
    [ -d "$m" ] || continue
    [ "$(devof "$m")" != "$(devof "${m%/*}")" ] || continue
    hdiutil detach -quiet "$m" 2>/dev/null || hdiutil detach -quiet -force "$m" 2>/dev/null
    if [ "$(devof "$m")" != "$(devof "${m%/*}")" ]; then
      echo "cannot detach the disk image at $m (device $(df "$m" 2>/dev/null | awk 'NR == 2 { print $1 }'))" >&2
      ok=1
    fi
  done
  return "$ok"
}
# The test root is deleted only once no disk image is attached below it; otherwise it is kept,
# with its path printed, and the run fails.
cleanup() {
  if ! detach_images; then
    echo "test root kept, a disk image is still attached: $root" >&2
    exit 1
  fi
  chmod -R u+rwx "$root" 2>/dev/null; rm -rf "$root"
}
trap cleanup EXIT
mkdir "$root/tmp" "$root/fake" "$root/callerbin" "$root/misebin" "$root/outside"
fake="$root/fake/stack"
printf '#!/bin/sh\necho fake stack "$@"\n' >"$fake"; chmod +x "$fake"
printf '#!/bin/sh\necho caller\n' >"$root/callerbin/onlycaller"; chmod +x "$root/callerbin/onlycaller"
printf '#!/bin/sh\necho real mise\n' >"$root/misebin/mise"; chmod +x "$root/misebin/mise"
echo keep >"$root/outside/file"; chmod 755 "$root/outside"
passed=0 failed=0
SECRET_FROM_CALLER=leak; export SECRET_FROM_CALLER
PATH="$root/callerbin:$PATH"

# Harness options for the next expect (word-split; the test paths have no spaces), and what a
# failed run may leave behind on purpose: "locked" (a replaced mode-000 directory is left
# alone), "unreadable" (the command's own unreadable directory, in the kept work directory) or
# "all".
opts='' leave='' absent=''
# expect <name> <exit> <output regex> <command...>: run the harness on the command.
expect() {
  local name=$1 want=$2 regex=$3; shift 3
  local got out why=
  # shellcheck disable=SC2086
  out=$(TMPDIR="$root/tmp" "$harness" $opts "$fake" "$@" 2>&1); got=$?
  [ "$got" -eq "$want" ] || why="exit $got, wanted $want"
  [ -z "$why" ] && ! printf '%s\n' "$out" | grep -Eq -- "$regex" && why="output does not match /$regex/"
  [ -z "$why" ] && [ -n "$absent" ] && printf '%s\n' "$out" | grep -Eq -- "$absent" && why="output matches /$absent/"
  # No run may leave a directory behind that its owner cannot read, or a mode-000 directory.
  if [ -z "$why" ] && [ "$leave" != unreadable ] && [ "$leave" != all ] && [ -n "$(find "$root/tmp" -type d ! -perm -u+rx -print 2>&1 | head -1)" ]; then
    why="an unreadable directory is left"
  fi
  if [ -z "$why" ] && [ "$leave" != locked ] && [ "$leave" != all ] && [ -n "$(find "$root/tmp" -name locked -print 2>/dev/null | head -1)" ]; then
    why="a locked directory is left"
  fi
  if [ -z "$why" ] && [ "$want" -eq 0 ] && [ -n "$(ls -A "$root/tmp")" ]; then why="a clean run kept its work directory"; fi
  if [ -z "$why" ]; then
    passed=$((passed + 1)); echo "ok   $name"
  else
    failed=$((failed + 1)); echo "FAIL $name: $why"; printf '%s\n' "$out" | sed 's/^/     /'
  fi
  chmod -R u+rwx "$root/tmp" 2>/dev/null; rm -rf "${root:?}/tmp/"*
  opts='' leave='' absent=''
}
pass() { passed=$((passed + 1)); echo "ok   $1"; }
flunk() { failed=$((failed + 1)); echo "FAIL $1"; [ -z "${2:-}" ] || printf '%s\n' "$2" | sed 's/^/     /'; }

# shellcheck disable=SC2016 # each command string is expanded by the child shell
{
expect 'clean command passes' 0 'tripwire clean' \
  sh -c 'stack compile >/dev/null && test -d "$HOME" && test "$PWD" = "$TRIPWIRE_PROJECT" && touch stack.lock'
expect 'stack on PATH is the given binary' 0 'tripwire clean' \
  sh -c 'test "$(stack x)" = "fake stack x" && test "$STACK_BIN" = "'"$fake"'"'
expect 'caller variables do not leak' 0 'tripwire clean' \
  sh -c 'test -z "${SECRET_FROM_CALLER:-}"'
expect 'the caller'"'"'s PATH is not inherited' 0 'tripwire clean' \
  sh -c 'command -v onlycaller && exit 1; case "$PATH" in *callerbin*) exit 1 ;; esac; exit 0'
opts="--path-dir $root/callerbin"
expect 'a --path-dir is on PATH' 0 'tripwire clean' \
  sh -c 'test "$(onlycaller)" = caller'
opts="--path-dir $root/misebin"
expect 'a mise in a --path-dir is refused' 2 "$root/misebin/mise is on the command's PATH" \
  sh -c 'exit 0'
expect 'TMPDIR is inside the work directory' 0 'tripwire clean' \
  sh -c 'test "$TMPDIR" = "$TRIPWIRE_WORK/tmp" && touch "$TMPDIR/x"'
chmod 444 "$root/outside/file"
expect 'a read-only tree (as Stack'"'"'s store keeps) is removed after a clean run' 0 'tripwire clean' \
  sh -c 'd="$STACK_DATA_DIR/store/t/1"; mkdir -p "$d" && touch "$d/f" && ln -s "'"$root/outside/file"'" "$d/out" &&
    ln -s "'"$root/outside"'" "$d/outdir" && chmod 444 "$d/f" && chmod 555 "$d" "${d%/*}"'
# shellcheck disable=SC2012 # ls -l, not find -perm: the mode as one string
if [ "$(ls -l "$root/outside/file" | cut -c1-10)" = -r--r--r-- ] && [ "$(ls -ld "$root/outside" | cut -c1-10)" = drwxr-xr-x ]; then
  pass 'making the work directory writable follows no symlink out of it'
else flunk 'the removal changed the mode of a file outside the work directory'; fi
chmod 644 "$root/outside/file"

expect 'mise is logged and fails' 3 'mise	cwd=.*argv=install node@20' \
  sh -c 'mise install node@20 || true'
expect 'pitchfork is logged with its parent' 3 'pitchfork	.*parent=.*sh' \
  sh -c 'pitchfork supervisor start; exit 0'
expect 'sentinel exits 87' 3 'mise was run' \
  sh -c 'mise --version; test $? -eq 87'
expect 'a cleared environment still trips (env -i PATH=$PATH mise)' 3 'mise	cwd=.*argv=--version' \
  sh -c 'env -i PATH="$PATH" mise --version; exit 0'
expect 'no environment at all still trips (env -i /abs/mise)' 3 'mise	cwd=.*argv=env' \
  sh -c 'env -i "$TRIPWIRE_WORK/tripwire/bin/mise" env; exit 0'
expect 'a deleted sentinel log fails' 3 'sentinel log .* is missing or unwritable' \
  sh -c 'rm "$TRIPWIRE_WORK/tripwire/sentinel.log"'
expect 'an unwritable sentinel log fails' 3 'sentinel log .* is missing or unwritable' \
  sh -c 'chmod 400 "$TRIPWIRE_WORK/tripwire/sentinel.log"'

expect 'mise.lock under .config/mise fails' 3 'mise or Pitchfork (file|directory) was created: project/\.config/mise' \
  sh -c 'mkdir -p .config/mise && touch .config/mise/mise.lock'
expect 'mise.toml in the project fails' 3 'file was created: project/mise\.toml' \
  sh -c 'touch mise.toml'
expect '.mise.local.toml fails' 3 'file was created: project/\.mise\.local\.toml' \
  sh -c 'touch .mise.local.toml'
expect 'a fresh .mise-daemon-version fails' 3 'file was created: stack/data/pg/\.mise-daemon-version' \
  sh -c 'mkdir -p "$STACK_DATA_DIR/pg" && echo postgres:17 >"$STACK_DATA_DIR/pg/.mise-daemon-version"'
expect 'a mise data directory under XDG_DATA_HOME fails' 3 'directory was created: home/\.local/share/mise/' \
  sh -c 'mkdir -p "$XDG_DATA_HOME/mise"'
expect 'pitchfork state under HOME fails' 3 'directory was created: home/\.local/state/pitchfork/' \
  sh -c 'mkdir -p "$HOME/.local/state/pitchfork"'
expect 'a provider file in TMPDIR fails' 3 'file was created: tmp/mise\.toml' \
  sh -c 'touch "$TMPDIR/mise.toml"'
expect 'Stack'"'"'s mise-version.json cache fails' 3 'file was created: stack/state/mise-version\.json' \
  sh -c 'echo {} >"$STACK_STATE_DIR/mise-version.json"'
expect 'a provider-env.json cache fails' 3 'file was created: stack/state/projects/app-1234\.provider-env\.json' \
  sh -c 'mkdir -p "$STACK_STATE_DIR/projects" && echo {} >"$STACK_STATE_DIR/projects/app-1234.provider-env.json"'
expect 'the mise.first switch fails' 3 'file was created: stack/data/bin/mise\.first' \
  sh -c 'mkdir -p "$STACK_DATA_DIR/bin" && touch "$STACK_DATA_DIR/bin/mise.first"'
expect 'a .stack/provider-config directory fails' 3 'directory was created: project/\.stack/provider-config/' \
  sh -c 'mkdir -p .stack/provider-config && touch .stack/provider-config/global.toml'
absent='incomplete|find:'
expect 'a provider name with a newline is reported as found, not as a find error' 3 'file was created: project/\.mise\.x' \
  sh -c 'touch "$(printf ".mise.x\ny.toml")"'
expect 'ordinary names containing mise pass (promises.js, premise.toml)' 0 'tripwire clean' \
  sh -c 'touch promises.js premise.toml mise-en-place.md compromise provider-config.md && mkdir -p .stack/other'

expect 'declared fixture passes' 0 'tripwire clean' \
  sh -c 'echo "[tools]" >.mise.toml && tripwire-fixture .mise.toml'
expect 'a declared fixture with a backslash in its name passes' 0 'tripwire clean' \
  sh -c 'f=$(printf ".mise.a%sb.toml" "\\") && echo x >"$f" && tripwire-fixture "$f" && test -f ".mise.a\\b.toml"'
expect 'changed fixture fails' 3 'declared fixture was changed: project/\.mise\.toml' \
  sh -c 'echo "[tools]" >.mise.toml && tripwire-fixture .mise.toml && echo node >>.mise.toml'

expect 'MISE dirs are unreadable' 0 'tripwire clean' \
  sh -c 'for d in "$MISE_DATA_DIR" "$MISE_CACHE_DIR" "$MISE_CONFIG_DIR" "$MISE_STATE_DIR"; do ls "$d" 2>/dev/null && exit 1; touch "$d/x" 2>/dev/null && exit 1; done; exit 0'
expect 'a chmod of a MISE dir fails' 3 'no longer 000' \
  sh -c 'chmod 700 "$MISE_STATE_DIR"'
leave=locked  # restored to 700 and kept: a non-empty directory is not rm -r'd
expect 'a write into a MISE dir fails' 3 'something was written into .*/locked/cache' \
  sh -c 'chmod 700 "$MISE_CACHE_DIR" && touch "$MISE_CACHE_DIR/x" && chmod 000 "$MISE_CACHE_DIR"'
leave=unreadable
expect 'an unreadable subtree fails the final walk' 3 'final walk of .* was incomplete' \
  sh -c 'mkdir -p hide/deep && chmod 000 hide'
expect 'a failing command fails without a trip' 1 'tripwire clean, but the command failed \(exit 4\)' \
  sh -c 'exit 4'
}

# A mode-000 directory replaced by a symlink to a directory outside: left alone, run failed,
# and the outside directory keeps its mode and contents.
leave=locked
# shellcheck disable=SC2016
expect 'a MISE dir replaced by a symlink is left alone' 3 'MISE_STATE_DIR .* was replaced or removed; left alone' \
  sh -c 'rmdir "$MISE_STATE_DIR" && ln -s "'"$root/outside"'" "$MISE_STATE_DIR"'
# shellcheck disable=SC2012
mode=$(ls -ld "$root/outside" | cut -c1-10)
if [ "$mode" = drwxr-xr-x ] && [ "$(cat "$root/outside/file")" = keep ] && [ "$(ls -A "$root/outside")" = file ]; then
  pass 'the symlinked outside directory is untouched'
else flunk "the outside directory changed: $mode" "$(ls -la "$root/outside")"; fi

# A cleanup diagnostic cannot be redirected through a symlink the command planted.
echo untouched >"$root/outside/target"
leave=locked  # restored to 700 and kept: a non-empty directory is not rm -r'd
# shellcheck disable=SC2016
expect 'diagnostics are not written through a planted symlink' 3 'something was written into' \
  sh -c 'ln -sf "'"$root/outside/target"'" "$TRIPWIRE_WORK/tripwire/errors" && chmod 700 "$MISE_CACHE_DIR" && touch "$MISE_CACHE_DIR/x" && chmod 000 "$MISE_CACHE_DIR"'
if [ "$(cat "$root/outside/target")" = untouched ]; then pass 'the planted symlink'"'"'s target is unchanged'
else flunk 'the planted symlink target was written' "$(cat "$root/outside/target")"; fi
rm -f "$root/outside/target"

# A mount point below the work directory: rm -r is not run, the run fails, the directory is
# kept. The mount table is a file the command fills in (NO_MISE_TRIPWIRE_MOUNTS).
: >"$root/mounts"
# shellcheck disable=SC2016
NO_MISE_TRIPWIRE_MOUNTS="$root/mounts" expect 'a mount point below the work directory keeps it' 3 '^  /.*/project/mnt$' \
  sh -c 'mkdir mnt && echo "$TRIPWIRE_WORK/project/mnt" >"'"$root/mounts"'"'
NO_MISE_TRIPWIRE_MOUNTS="$root/no-such-mount-table" expect 'an unreadable mount table keeps the work directory' 3 'cannot list mount points' \
  sh -c 'exit 0'

# A real mount point below the work directory, named with " on " (which defeated parsing
# mount(8)), found by the device walk even with an empty NO_MISE_TRIPWIRE_MOUNTS file: the hook
# only adds. macOS mounts a disk image without root. Skipped only without hdiutil; a failure to
# create or attach the image fails the test. The EXIT trap detaches it if the run stops early.
if command -v hdiutil >/dev/null 2>&1; then
  if ! hdiutil create -quiet -size 2m -fs HFS+ -volname tripwire "$root/disk.dmg"; then
    flunk 'real mount: hdiutil cannot create the disk image'
  else
    : >"$root/empty-mounts"
    # shellcheck disable=SC2016
    out=$(TMPDIR="$root/tmp" NO_MISE_TRIPWIRE_MOUNTS="$root/empty-mounts" "$harness" "$fake" \
      sh -c 'mkdir "cache on disk" && hdiutil attach -quiet -nobrowse -noautoopen -mountpoint "$PWD/cache on disk" "'"$root/disk.dmg"'"' 2>&1); got=$?
    if ! printf '%s\n' "$out" | grep -q '^  [0-9]* .*/project/cache on disk$'; then
      flunk "real mount: not attached, or not reported (exit $got)" "$out"
    elif [ "$got" -ne 3 ] || [ ! -d "$(echo "$root"/tmp/*/project)" ]; then
      flunk "real mount: exit $got, or the work directory was not kept" "$out"
    else
      pass 'a real mount point below the work directory keeps it, despite an empty mounts hook'
    fi
    # A detach that fails is reported, with the device, and fails: hdiutil stubbed to fail.
    mkdir "$root/stubbin" && printf '#!/bin/sh\nexit 1\n' >"$root/stubbin/hdiutil" && chmod +x "$root/stubbin/hdiutil"
    if out=$(PATH="$root/stubbin:$PATH"; detach_images 2>&1); then
      flunk 'real mount: a failed detach was not reported' "$out"
    elif printf '%s\n' "$out" | grep -q 'cannot detach the disk image at .*cache on disk (device /dev/disk'; then
      pass 'a failed detach is reported with its device'
    else flunk 'real mount: failed detach message' "$out"; fi
    if detach_images; then
      pass 'the disk image is detached'
      chmod -R u+rwx "$root/tmp" 2>/dev/null; rm -rf "${root:?}/tmp/"*
    else
      # Stop here: every later test cleans `$root/tmp` recursively, which would reach into
      # the volume still mounted there. The EXIT trap retries the detach and keeps the root.
      flunk 'real mount: the disk image is still attached; the test root is kept'
      exit 1
    fi
  fi
else
  echo "skip a real mount point below the work directory (needs hdiutil)"
fi

# The work directory itself moved aside and replaced: nothing in either is touched.
leave=all
# shellcheck disable=SC2016
expect 'a replaced work directory is left alone' 3 'is no longer the directory the harness made; left alone' \
  sh -c 'mv "$TRIPWIRE_WORK" "$TRIPWIRE_WORK.moved" && mkdir -p "$TRIPWIRE_WORK/tripwire" && : >"$TRIPWIRE_WORK/tripwire/sentinel.log"'

out=$("$harness" "$root/missing" true 2>&1); got=$?
if [ "$got" -eq 2 ]; then pass 'a missing binary is a usage error'
else flunk "a missing binary: exit $got" "$out"; fi

# TERM to the harness: passed on to the command, which is waited for; then cleanup, exit 143.
# A walkfile the caller exported is not the harness's: it must survive the early exit.
echo victim >"$root/victim"
# shellcheck disable=SC2016
TMPDIR="$root/tmp" walkfile="$root/victim" "$harness" "$fake" sh -c 'trap "exit 0" TERM; echo $$ >"$TRIPWIRE_WORK/started"; while :; do sleep 1; done' >/dev/null 2>&1 &
hpid=$!
started=
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
  started=$(cat "$root"/tmp/*/started 2>/dev/null) && [ -n "$started" ] && break
  sleep 0.5
done
kill -TERM "$hpid"
wait "$hpid"; got=$?
if [ -z "$started" ]; then flunk 'signal: the command never started'
elif [ "$got" -ne 143 ]; then flunk "signal: exit $got, wanted 143"
elif kill -0 "$started" 2>/dev/null; then flunk 'signal: the command is still running'
elif [ -n "$(find "$root/tmp" -name locked -print)" ]; then flunk 'signal: a locked directory is left'
elif [ "$(cat "$root/victim" 2>/dev/null)" != victim ]; then flunk 'signal: the caller'"'"'s walkfile was deleted'
else pass 'TERM is passed on, waited for, and cleaned up after (exit 143); a caller walkfile survives'; fi
chmod -R u+rwx "$root/tmp" 2>/dev/null; rm -rf "${root:?}/tmp/"*

# The sentinel template alone: one quoted line per run, exit 87, and loud when it cannot log.
mkdir "$root/s" && ln -s "$here/sentinel.sh" "$root/s/mise"
(cd "$root/s" && TRIPWIRE_LOG="$root/s/log" ./mise exec -- "a b" 'c	d' 2>/dev/null); got=$?
if [ "$got" -eq 87 ] && [ "$(wc -l <"$root/s/log" | tr -d ' ')" = 1 ] && grep -q "^mise	cwd=.*argv=exec -- a\\\\ b" "$root/s/log"; then
  pass 'sentinel logs one quoted line and exits 87'
else
  flunk "sentinel: exit $got" "$(cat "$root/s/log" 2>/dev/null)"
fi
out=$(cd "$root/s" && TRIPWIRE_LOG="$root/s/no/such/dir/log" ./mise x 2>&1); got=$?
if [ "$got" -eq 87 ] && printf '%s\n' "$out" | grep -q 'could not write its log'; then
  pass 'sentinel that cannot log says so and still exits 87'
else flunk "sentinel without a log: exit $got" "$out"; fi

# The scenario table: run.sh --check accepts it, and refuses a pending row, a missing script, a
# script that lacks the id and an unknown `needs`.
if out=$("$here/run.sh" --check 2>&1); then pass "run.sh --check accepts scenarios.tsv ($out)"
else flunk 'run.sh --check refuses scenarios.tsv' "$out"; fi
mkdir "$root/table"
cp "$here/run.sh" "$here/scenarios.sh" "$root/table/"
for bad in 'pending	none	still pending' 'nosuch.sh	none	a missing script' 'scenarios.sh	none	a script without the id' 'scenarios.sh	sometimes	an unknown need'; do
  { printf 'id\tscript\tneeds\tcovers\n'; printf 'compile-install\tscenarios.sh\tnetwork\tfine\n'; printf 'unknown-id\t%s\n' "$bad"; } >"$root/table/scenarios.tsv"
  case "$bad" in *'unknown need') sed -i.bak 's/^unknown-id/down/' "$root/table/scenarios.tsv" ;; esac
  if out=$("$root/table/run.sh" --check 2>&1); then flunk "run.sh --check accepts a row with ${bad##*	}" "$out"
  else pass "run.sh --check refuses ${bad##*	}"; fi
done

echo "$passed passed, $failed failed"
[ "$failed" -eq 0 ]
