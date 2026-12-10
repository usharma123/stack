#!/usr/bin/env bash
# Run the scenarios of scenarios.tsv, each through harness.sh against one Stack binary.
#   tests/e2e/no-mise-tripwire/run.sh [--network] [--path-dir DIR]... <stack-binary> [id...]
#   tests/e2e/no-mise-tripwire/run.sh --check
# Without --network only the scenarios that need nothing beyond this machine run; a row that
# needs the network (it downloads the releases stack.lock pins) is reported as skipped. With
# --network every selected row runs. Naming ids runs only those. --path-dir is passed to the
# harness (it refuses a directory holding mise or pitchfork). Each scenario's result is printed
# and, when TRIPWIRE_RESULTS names a file, appended to it as one JSON line. Exit 0 only when
# every scenario that ran passed; one failure does not stop the others.
# --check validates scenarios.tsv alone and runs nothing: every row has a script that exists
# and knows its id, `network` or `none` in `needs`, and no row is `pending`.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
table="$here/scenarios.tsv"
usage() { sed -n '3,4p' "$0" | sed 's/^#  */usage: /' >&2; exit 2; }

# The rows of the table, without comments and the header: id, script, needs, covers.
rows() { awk -F'\t' '!/^#/ && NF && $1 != "id"' "$table"; }

check() {
  local bad=0 n=0 id script needs covers extra
  while IFS=$'\t' read -r id script needs covers extra; do
    n=$((n + 1))
    if [ -z "$covers" ] || [ -n "$extra" ]; then echo "scenarios.tsv: $id: not four tab-separated fields" >&2; bad=1; continue; fi
    case "$script" in
      pending) echo "scenarios.tsv: $id is still pending" >&2; bad=1; continue ;;
      */*|.*) echo "scenarios.tsv: $id: script $script is not a file in this directory" >&2; bad=1; continue ;;
    esac
    [ -f "$here/$script" ] || { echo "scenarios.tsv: $id: no script $script" >&2; bad=1; continue; }
    # Its case label (`  a|b|c)`) names the id.
    grep -Eq "^  ([a-z-]+\|)*$id(\|[a-z-]+)*\)" "$here/$script" \
      || { echo "scenarios.tsv: $id: $script does not know it" >&2; bad=1; }
    case "$needs" in network|none) ;; *) echo "scenarios.tsv: $id: needs is '$needs', not network or none" >&2; bad=1 ;; esac
  done < <(rows)
  [ "$n" -gt 0 ] || { echo "scenarios.tsv: no scenarios" >&2; bad=1; }
  [ -z "$(rows | cut -f1 | sort | uniq -d)" ] || { echo "scenarios.tsv: duplicate ids: $(rows | cut -f1 | sort | uniq -d | tr '\n' ' ')" >&2; bad=1; }
  return "$bad"
}

network=false
opts=()
while [ $# -gt 0 ]; do
  case "$1" in
    --check) [ $# -eq 1 ] || usage; check && echo "scenarios.tsv: $(rows | wc -l | tr -d ' ') scenarios, none pending"; exit ;;
    --network) network=true; shift ;;
    --path-dir) [ $# -ge 2 ] || usage; opts+=(--path-dir "$2"); shift 2 ;;
    -*) usage ;;
    *) break ;;
  esac
done
[ $# -ge 1 ] || usage
binary=$1
shift
check || exit 2
wanted=" $* "
for id in "$@"; do rows | cut -f1 | grep -qx -- "$id" || { echo "no scenario $id in scenarios.tsv" >&2; exit 2; }; done

record() {
  echo "=== $1: $2${3:+ ($3)}"
  if [ -n "${TRIPWIRE_RESULTS:-}" ]; then
    printf '{"scenario":"%s","result":"%s","needs":"%s","seconds":%s}\n' "$1" "$2" "$4" "${5:-0}" >>"$TRIPWIRE_RESULTS"
  fi
}
failed=0 ran=0
while IFS=$'\t' read -r id script needs _; do
  [ "$wanted" = "  " ] || case "$wanted" in *" $id "*) ;; *) continue ;; esac
  if [ "$needs" = network ] && [ "$network" != true ]; then
    record "$id" skipped "needs the network; run with --network" "$needs"
    continue
  fi
  echo "=== $id"
  start=$(date +%s)
  "$here/harness.sh" ${opts[@]+"${opts[@]}"} "$binary" bash "$here/$script" "$id" </dev/null
  status=$?
  seconds=$(( $(date +%s) - start ))
  ran=$((ran + 1))
  case "$status" in
    0) record "$id" passed "" "$needs" "$seconds" ;;
    3) record "$id" tripped "Stack used mise or Pitchfork, or left their files" "$needs" "$seconds"; failed=1 ;;
    *) record "$id" failed "exit $status" "$needs" "$seconds"; failed=1 ;;
  esac
done < <(rows)
echo "no-mise tripwire: $ran scenario(s) ran$([ "$failed" -eq 0 ] && echo ', all passed' || echo ', some failed')"
exit "$failed"
