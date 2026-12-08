#!/usr/bin/env bash
# The no-mise gate: every mise/Pitchfork/provider name in a commit's paths and text, matched per
# token occurrence, and each one either an ordinary word (words.txt), allow-listed (allow.tsv),
# or a finding. See README.md in this directory.
#   verification/no-mise/gate.sh [--report|--enforce|--list] [-C DIR] [--allow FILE]
#                                [--words FILE] [COMMIT]
# COMMIT defaults to HEAD. --report (the default) prints a summary by top-level area and exits 0;
# --enforce prints the same and exits 1 on any undisposed occurrence or stale, changed or
# ambiguous allow-list entry; --list prints those as TSV (area, kind, path, line, token, text)
# and exits 0.
# A malformed allow-list or word list, a bad argument, or a tree the gate cannot represent (a
# path or symlink target with a control character, a submodule) exits 2 in every mode.
# Needs bash 3.2+, git and a POSIX awk.
set -euo pipefail
export LC_ALL=C

here=$(cd "$(dirname "$0")" && pwd)
# `-` and `_` are interchangeable inside every multi-word name.
pattern='mise|pitchfork|provider[-_]lock|stack[-_]sidecars|lockfile[-_]version|tracked[-_]configs|trusted[-_]configs|provider[-_]config|provider[-_]env|mr[-_]boxington|packslip|env[-_]shell[-_]expand|skip[-_]deps|no[-_]timings|installs/<tool>|PREFER[-_]MANAGED'

usage() { sed -n '5,12p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
mode=report repo=. allow="$here/allow.tsv" words="$here/words.txt" commit=
while [ $# -gt 0 ]; do
  case "$1" in
    --report) mode=report ;;
    --enforce) mode=enforce ;;
    --list) mode=list ;;
    -C) [ $# -ge 2 ] || usage; repo=$2; shift ;;
    --allow) [ $# -ge 2 ] || usage; allow=$2; shift ;;
    --words) [ $# -ge 2 ] || usage; words=$2; shift ;;
    -h|--help) usage ;;
    -*) echo "unknown option $1" >&2; usage ;;
    *) [ -z "$commit" ] || usage; commit=$1 ;;
  esac
  shift
done
for f in "$allow" "$words"; do [ -r "$f" ] || { echo "cannot read $f" >&2; exit 2; }; done
# git grep searches only the current directory of a subdirectory; run from the top.
repo=$(git -C "$repo" rev-parse --show-toplevel) || exit 2
sha=$(git -C "$repo" rev-parse --verify --quiet "${commit:-HEAD}^{commit}") \
  || { echo "not a commit: ${commit:-HEAD}" >&2; exit 2; }
lower=$(printf '%s' "$pattern" | tr '[:upper:]' '[:lower:]')
# Flag names that are also English phrases count only as a whole word: no letter, digit or
# underscore right before or after them, so `--no-timings` and `no_timings` count but
# `assert_no_timings` does not. Every other name counts inside a longer identifier too
# (`is_mr_boxington`, `FAKE_MISE`).
bounded='no[-_]timings|skip[-_]deps'

work=$(mktemp -d "${TMPDIR:-/tmp}/no-mise-gate.XXXXXX")
trap 'rm -rf "$work"' EXIT
TAB=$(printf '\t')

# Every tracked entry, directories (-t) included so their names are scanned too, NUL-delimited.
# Newlines become \001 and NULs newlines, so a path with a newline, a tab or any other control
# character shows up as one and is refused: the gate does not try to represent it. A submodule
# (gitlink) cannot be scanned and is refused too.
git -C "$repo" ls-tree -r -t --full-tree -z "$sha" >"$work/tree.z" || { echo "git ls-tree failed" >&2; exit 2; }
tr '\n\000' '\001\n' <"$work/tree.z" >"$work/tree"
awk -F'\t' -v TAB="$TAB" '
  { p = substr($0, index($0, TAB) + 1); split($1, m, " ") }
  p ~ /[\001-\037\177]/ || index($0, TAB) == 0 {
    gsub(/[\001-\037\177]/, "?", p); print "a tracked path has a control character (newline, tab, ...): " p > "/dev/stderr"; bad = 1; next }
  m[1] == "160000" { print "a submodule cannot be scanned: " p > "/dev/stderr"; bad = 1; next }
  m[1] == "120000" { print m[3] TAB p > LINKS }
  END { exit bad ? 2 : 0 }' LINKS="$work/links" "$work/tree" || exit 2
: >>"$work/links"

# The text of every tracked blob, whatever .gitattributes says (-a: `binary` and `-diff` cannot
# hide a file, and a binary blob containing a name is a finding like any other). git grep exits
# 1 when nothing matches; anything above that is an error.
status=0
git -C "$repo" grep -z -a -n -i -E "$pattern" "$sha" -- >"$work/grep" || status=$?
[ "$status" -le 1 ] || { echo "git grep failed ($status)" >&2; exit 2; }
# Fields are NUL-separated and a binary line may hold NULs of its own: NULs become \001 (and
# \001s \002), so the first two \001s are the separators and a later one marks a line that held
# a NUL. Such a line never matches a `line` entry, only a `blob` entry.
tr '\000\001' '\001\002' <"$work/grep" >"$work/content"
# git grep skips symlinks: each link's target text is scanned as line 1 of the link's path. A
# target with a control character is refused.
while IFS="$TAB" read -r id path; do
  target=$(git -C "$repo" cat-file blob "$id") || { echo "cannot read the link $path" >&2; exit 2; }
  size=$(git -C "$repo" cat-file -s "$id")
  case "$target" in *[[:cntrl:]]*) echo "a symlink target has a control character: $path" >&2; exit 2 ;; esac
  [ "${#target}" -eq "$size" ] || { echo "a symlink target has a control character: $path" >&2; exit 2; }
  printf '%s:%s\001%s\001%s\n' "$sha" "$path" 1 "$target" >>"$work/content"
done <"$work/links"

awk -v PAT="$lower" -v BOUND="$bounded" -v PREFIXLEN=$((${#sha} + 1)) -f "$here/gate.awk" \
  phase=words "$words" phase=allow "$allow" phase=tree "$work/tree" phase=content "$work/content" \
  >"$work/out" || exit 2

count() { awk -F'\t' -v n="$1" '$1 == "S" && $2 == n { print $3 }' "$work/out"; }
grep '^U' "$work/out" | cut -f2- >"$work/undisposed" || true
grep '^E' "$work/out" | cut -f2- >"$work/entries" || true
undisposed=$(count undisposed)
problems=$(awk 'END { print NR }' "$work/entries")

if [ "$mode" = list ]; then
  printf 'area\tkind\tpath\tline\ttoken\ttext\n'
  cat "$work/undisposed"
  # An allow-list problem: kind stale, changed or ambiguous; token the entry kind; text its key.
  awk -F'\t' -v OFS='\t' '{ print $1, $2, $4, "-", $3, $5 }' "$work/entries"
  exit 0
fi

echo "no-mise gate ($mode) at $sha"
printf '  %s occurrences: %s ordinary words filtered, %s allow-listed, %s undisposed\n' \
  "$(count occurrences)" "$(count filtered)" "$(count disposed)" "$undisposed"
if [ "$undisposed" -gt 0 ]; then
  echo
  printf '  %-20s %8s %8s %8s\n' area path content files
  awk -F'\t' -v OFS='\t' '{ n[$1]++; if ($2 == "path") p[$1]++; else c[$1]++
                            if (!(($1, $3) in seen)) { seen[$1, $3] = 1; f[$1]++ } }
       END { for (a in n) print a, p[a] + 0, c[a] + 0, f[a] }' "$work/undisposed" \
    | sort | awk -F'\t' '{ printf "  %-20s %8d %8d %8d\n", $1, $2, $3, $4; P += $2; C += $3; F += $4 }
                         END { printf "  %-20s %8d %8d %8d\n", "total", P, C, F }'
  echo
  echo '  most frequent tokens:'
  # awk, not head: head would stop reading, and pipefail would make that sort's SIGPIPE fatal.
  cut -f5 "$work/undisposed" | sort | uniq -c | sort -k1,1nr -k2 | awk '{ sub(/^ */, "    ") } NR <= 10'
fi
if [ "$problems" -gt 0 ]; then
  echo
  echo "  $problems allow-list entr$([ "$problems" -eq 1 ] && echo y || echo ies) stale, changed or ambiguous:"
  awk -F'\t' '{ printf "    %s: %s %s entry for %s (%s)\n", $6, $2, $3, $4, $5 }' "$work/entries"
fi
if [ "$mode" = enforce ]; then
  if [ "$undisposed" -gt 0 ] || [ "$problems" -gt 0 ]; then
    echo "no-mise gate failed: run with --list for every occurrence" >&2
    exit 1
  fi
  echo "no-mise gate passed"
fi
exit 0
