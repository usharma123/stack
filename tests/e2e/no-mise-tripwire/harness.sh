#!/usr/bin/env bash


#   tests/e2e/no-mise-tripwire/harness.sh [--path-dir DIR]... <stack-binary> <command> [args...]
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
usage() { sed -n '4p' "$0" | sed 's/^#  */usage: /' >&2; exit 2; }
die() { echo "no-mise tripwire: $*" >&2; exit 2; }

extra=
while [ $# -gt 0 ]; do
  case "$1" in
    --path-dir)
      [ $# -ge 2 ] || usage
      case "$2" in /*) ;; *) die "--path-dir needs an absolute path: $2" ;; esac
      case "$2" in *:*) die "--path-dir cannot contain a colon: $2" ;; esac
      [ -d "$2" ] || die "--path-dir is not a directory: $2"
      extra="$extra:$2"; shift 2 ;;
    --) shift; break ;;
    -*) usage ;;
    *) break ;;
  esac
done
[ $# -ge 2 ] || usage
bindir=$(cd "$(dirname "$1")" 2>/dev/null && pwd -P) || die "no directory for $1"
binary="$bindir/${1##*/}"; shift
[ -f "$binary" ] && [ -x "$binary" ] || die "$binary is not an executable file"
case "$bindir" in *:*) die "the binary's directory cannot contain a colon: $bindir" ;; esac
[ "$(id -u)" -ne 0 ] || echo "warning: running as root, so mode 000 does not stop reads" >&2
bash_path=$(command -v bash) || die "no bash on PATH"
case "$bash_path" in /*) ;; *) die "bash is not an absolute path: $bash_path" ;; esac

system=/usr/bin:/bin:/usr/sbin:/sbin
old_ifs=$IFS; IFS=:
for d in $bindir:$system$extra; do
  for name in mise pitchfork; do
    if [ -e "$d/$name" ] || [ -L "$d/$name" ]; then IFS=$old_ifs; die "$d/$name is on the command's PATH"; fi
  done
done
IFS=$old_ifs

if stat -c '%d:%i' / >/dev/null 2>&1; then
  ident() { stat -c '%d:%i' -- "$1" 2>/dev/null; }
  devstat=(stat -c '%d %n' --)
else
  ident() { stat -f '%d:%i' -- "$1" 2>/dev/null; }
  devstat=(stat -f '%d %N' --)
fi
same() { [ -d "$1" ] && [ ! -L "$1" ] && [ "$(ident "$1")" = "$2" ]; }

base=${TMPDIR:-/tmp}
work=$(mktemp -d "${base%/}/stack-tripwire.XXXXXX") || die "cannot make a work directory under $base"
canon=$(cd "$work" 2>/dev/null && pwd -P) || die "cannot canonicalise $work"
case "$canon" in
  /*/*) ;;
  *) die "unsafe work directory: '$canon'" ;;
esac
case "$canon" in *[!A-Za-z0-9/._+-]*) rmdir "$work"; die "the work directory has unusual characters: $canon" ;; esac
work=$canon
work_id=$(ident "$work") && [ -n "$work_id" ] || die "cannot stat $work"

bin="$work/tripwire/bin" locked="$work/locked" home="$work/home"
project="$work/project" log="$work/tripwire/sentinel.log" fixtures="$work/tripwire/fixtures"
dirs=(data cache config state)
ids=(- - - -)
locked_id=
failed=0 restored=0 child='' pending='' walkfile='' signal=''
fail() { echo "no-mise tripwire: $*" >&2; failed=1; }

restore() {
  [ "$restored" -eq 0 ] || return 0
  restored=1
  trap 'pending=130' INT
  trap 'pending=143' TERM
  restore_locked
  trap 'exit 130' INT
  trap 'exit 143' TERM
  [ -z "$pending" ] || exit "$pending"
}
restore_locked() {
  [ -n "$locked_id" ] || return 0
  if ! same "$work" "$work_id" || ! same "$locked" "$locked_id"; then
    fail "$locked is no longer the directory the harness made; left alone"
    return 0
  fi
  local i p mode listing out ok=1
  for i in 0 1 2 3; do
    p="$locked/${dirs[i]}"
    if [ "${ids[i]}" = - ]; then
      if [ -d "$p" ] && [ ! -L "$p" ]; then rmdir "$p" 2>/dev/null || { fail "cannot remove $p"; ok=0; }; fi
      continue
    fi
    if ! same "$p" "${ids[i]}"; then
      fail "MISE_$(echo "${dirs[i]}" | tr '[:lower:]' '[:upper:]')_DIR ($p) was replaced or removed; left alone"
      ok=0; continue
    fi
    # shellcheck disable=SC2012
    mode=$(ls -ld "$p" | cut -c1-10)
    [ "$mode" = d--------- ] || fail "the mode of $p is no longer 000 ($mode)"
    chmod 700 "$p" || { fail "cannot restore the mode of $p"; ok=0; continue; }
    if ! listing=$(ls -A "$p" 2>&1); then fail "cannot list $p: $listing"; ok=0; continue; fi
    if [ -n "$listing" ]; then fail "something was written into $p"; ok=0; continue; fi
    out=$(rmdir "$p" 2>&1) || { fail "cannot remove $p: $out"; ok=0; }
  done
  [ "$ok" -eq 1 ] || return 0
  out=$(rmdir "$locked" 2>&1) || fail "cannot remove $locked: $out"
}

mounts_under() {
  local list='' extra dev out
  if [ -r /proc/self/mountinfo ]; then
    list=$(awk '{ print $5 }' /proc/self/mountinfo) || return 1
  elif [ "$(uname -s)" = Linux ]; then
    return 1
  fi
  if [ -n "${NO_MISE_TRIPWIRE_MOUNTS:-}" ]; then
    extra=$(cat "$NO_MISE_TRIPWIRE_MOUNTS") || return 1
    list="$list
$extra"
  fi
  printf '%s\n' "$list" | W=$1 awk '$0 == ENVIRON["W"] || index($0, ENVIRON["W"] "/") == 1'
  dev=$(ident "$1") && dev=${dev%%:*} && [ -n "$dev" ] || return 1
  out=$(find -P "$1" -xdev -type d -exec "${devstat[@]}" {} + 2>&1) || return 1
  printf '%s\n' "$out" | D=$dev awk 'index($0, ENVIRON["D"] " ") != 1'
}
# shellcheck disable=SC2329
on_exit() { restore; [ -z "${walkfile:-}" ] || rm -f "$walkfile"; [ "$failed" -eq 0 ] || exit 3; }
trap on_exit EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$bin" "$home/.config" "$home/.local/share" "$home/.local/state" "$home/.cache" \
  "$work/stack/state" "$work/stack/data" "$work/stack/cache" "$work/tmp" "$project" "$locked" || exit 2
locked_id=$(ident "$locked") && [ -n "$locked_id" ] || exit 2
: >"$log"; : >"$fixtures"
{
  printf '#!%s\n' "$bash_path"
  printf "log='%s'\n" "$log"
  sed '1d; /^log=/d' "$here/sentinel.sh"
} >"$bin/sentinel" || exit 2
chmod +x "$bin/sentinel"
ln -s sentinel "$bin/mise"
ln -s sentinel "$bin/pitchfork"
ln -s "$binary" "$bin/stack"
cat >"$bin/tripwire-fixture" <<EOF
#!/bin/sh
# Declare files the scenario planted on purpose: checksum and path, checked after the run.
for f in "\$@"; do
  case "\$f" in /*) p=\$f ;; *) p="\$PWD/\$f" ;; esac
  case "\$p" in *[![:print:]]*) echo "tripwire-fixture: unprintable path" >&2; exit 1 ;; esac
  sum=\$(cksum <"\$p") || exit 1
  printf '%s\t%s\n' "\$sum" "\$p" >>'$fixtures'
done
EOF
chmod +x "$bin/tripwire-fixture"
read_ids=()
for i in 0 1 2 3; do
  mkdir "$locked/${dirs[i]}" || exit 2
  read_ids[i]=$(ident "$locked/${dirs[i]}") && [ -n "${read_ids[i]}" ] || exit 2
done
for i in 0 1 2 3; do
  ids[i]=${read_ids[i]}
  chmod 000 "$locked/${dirs[i]}" || exit 2
done

names=()
while read -r kind glob rest; do
  case "$kind" in ''|'#'*) continue ;; esac
  case "$kind" in name|path) ;; *) die "provider-files.txt: unknown kind $kind" ;; esac
  [ -n "$glob" ] && [ -z "$rest" ] || die "provider-files.txt: bad line: $kind $glob $rest"
  [ ${#names[@]} -eq 0 ] || names+=(-o)
  names+=("-$kind" "$glob")
done <"$here/provider-files.txt"

exec 3<&0
(
  cd "$project" || exit 2
  exec env -i \
    PATH="$bin:$bindir:$system$extra" TMPDIR="$work/tmp" LANG="${LANG:-C}" LC_ALL="${LC_ALL:-}" TERM="${TERM:-dumb}" \
    HOME="$home" USER="$(id -un)" \
    XDG_CONFIG_HOME="$home/.config" XDG_DATA_HOME="$home/.local/share" \
    XDG_STATE_HOME="$home/.local/state" XDG_CACHE_HOME="$home/.cache" \
    STACK_STATE_DIR="$work/stack/state" STACK_DATA_DIR="$work/stack/data" STACK_CACHE_DIR="$work/stack/cache" \
    MISE_DATA_DIR="$locked/data" MISE_CACHE_DIR="$locked/cache" \
    MISE_CONFIG_DIR="$locked/config" MISE_STATE_DIR="$locked/state" \
    TRIPWIRE_WORK="$work" TRIPWIRE_PROJECT="$project" STACK_BIN="$binary" \
    "$@"
) <&3 &
child=$!
trap 'signal=TERM; kill -TERM "$child" 2>/dev/null' TERM
trap 'signal=INT; kill -TERM "$child" 2>/dev/null' INT
while :; do
  wait "$child"; status=$?
  kill -0 "$child" 2>/dev/null || break
done
trap - INT TERM
if [ -n "$signal" ]; then
  restore
  echo "no-mise tripwire: stopped by $signal; work directory kept: $work" >&2
  [ "$signal" = INT ] && exit 130
  exit 143
fi

if ! [ -f "$log" ] || [ -L "$log" ] || ! [ -w "$log" ]; then
  fail "the sentinel log $log is missing or unwritable, so a run of mise may have gone unrecorded"
elif [ -s "$log" ]; then
  fail "mise or pitchfork was run:"
  sed 's/^/  /' "$log" >&2
fi
restore

walkfile=$(mktemp "${base%/}/stack-tripwire-walk.XXXXXX") || { fail "cannot make a file for the final walk"; exit 3; }
errors=$(find "$work" \( -path "$locked" -prune \) -o \( -path "$bin/mise" -o -path "$bin/pitchfork" \) \
  -o \( "${names[@]}" \) -print0 2>&1 >"$walkfile")
walk=$?
if [ "$walk" -ne 0 ] || [ -n "$errors" ]; then
  fail "the final walk of $work was incomplete (find exit $walk):"
  printf '%s\n' "$errors" | sed 's/^/  /' >&2
fi
while IFS= read -r -d '' path; do
  declared=$(P=$path awk -F'\t' '$2 == ENVIRON["P"] { s = $1 } END { print s }' "$fixtures")
  if [ -n "$declared" ] && [ -f "$path" ] && [ ! -L "$path" ] && [ "$(cksum <"$path")" = "$declared" ]; then continue; fi
  if [ -d "$path" ] && [ ! -L "$path" ]; then
    fail "a mise or Pitchfork directory was created: ${path#"$work"/}/"
  elif [ -n "$declared" ]; then
    fail "a declared fixture was changed: ${path#"$work"/}"
  else
    fail "a mise or Pitchfork file was created: ${path#"$work"/}"
  fi
done <"$walkfile"
rm -f "$walkfile"
walkfile=''

if [ "$failed" -ne 0 ]; then
  echo "no-mise tripwire failed (command exit $status); work directory kept: $work" >&2
  exit 3
fi
if [ "$status" -ne 0 ]; then
  echo "no-mise tripwire clean, but the command failed (exit $status); work directory kept: $work" >&2
  exit 1
fi
if ! same "$work" "$work_id"; then
  fail "$work is no longer the directory the harness made; left alone"
  exit 3
fi
if ! mounts=$(mounts_under "$work"); then
  fail "cannot list mount points, so $work is kept"
  exit 3
fi
if [ -n "$mounts" ]; then
  fail "mount points (or entries that could not be checked) under $work, so it is kept:"
  printf '%s\n' "$mounts" | sed 's/^/  /' >&2
  exit 3
fi
if ! out=$(chmod -R u+w "$work" 2>&1) || ! out=$(rm -rf "$work" 2>&1); then
  fail "cannot remove $work: $out"
  exit 3
fi
echo "no-mise tripwire clean"
exit 0
