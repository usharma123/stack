#!/usr/bin/env bash
# The no-mise gate: every mise/Pitchfork/provider name in a commit's paths and text, matched per
# token occurrence, and each one either an ordinary word (words.txt), allow-listed (allow.tsv),
# or a finding. See README.md in this directory.
#   verification/no-mise/gate.sh [--report|--enforce|--list] [-C DIR] [--allow FILE]
#                                [--words FILE] [COMMIT]
# COMMIT defaults to HEAD. --report (the default) prints a summary by top-level area and exits 0;
# --enforce prints the same and exits 1 on any undisposed occurrence or stale or changed
# allow-list entry; --list prints those as TSV (area, kind, path, line, token, text) and exits 0.
# A malformed allow-list or word list, or a bad argument, exits 2 in every mode.
# Needs bash 3.2+, git and a POSIX awk.
set -euo pipefail
export LC_ALL=C

here=$(cd "$(dirname "$0")" && pwd)
pattern='mise|pitchfork|provider_lock|stack_sidecars|lockfile_version|tracked-configs|trusted-configs|provider-config|provider-env|mr_boxington|packslip|env_shell_expand|skip-deps|no-timings|installs/<tool>|PREFER_MANAGED'

usage() { sed -n '5,10p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 2; }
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

work=$(mktemp -d "${TMPDIR:-/tmp}/no-mise-gate.XXXXXX")
trap 'rm -rf "$work"' EXIT
git -C "$repo" ls-tree -r --full-tree -z "$sha" | tr '\0' '\n' >"$work/tree"
# git grep exits 1 when nothing matches; anything above that is an error.
status=0
git -C "$repo" grep -z -nIiE "$pattern" "$sha" -- >"$work/grep" || status=$?
[ "$status" -le 1 ] || { echo "git grep failed ($status)" >&2; exit 2; }
tr '\0' '\t' <"$work/grep" >"$work/content"

awk -v PAT="$lower" -v PREFIXLEN=$((${#sha} + 1)) -f "$here/gate.awk" \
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
  # An allow-list problem: kind stale or changed, token the entry kind, text the entry key.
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
  cut -f5 "$work/undisposed" | sort | uniq -c | sort -k1,1nr -k2 | head -10 | sed 's/^ */    /'
fi
if [ "$problems" -gt 0 ]; then
  echo
  echo "  $problems allow-list entr$([ "$problems" -eq 1 ] && echo y || echo ies) stale or changed:"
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
