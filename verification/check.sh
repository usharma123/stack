#!/usr/bin/env bash
set -euo pipefail
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
skills=("$@")
[ ${#skills[@]} -gt 0 ] || skills=(pgtemplate session snapshot endpoints bundles ports-mcp store)
rust_only=false
if [ "${VERIFY_SKIP_MODELS:-0}" = 1 ]; then
  [ "${VERIFY_SKIP_RUST:-0}" != 1 ] || { echo "VERIFY_SKIP_MODELS=1 and VERIFY_SKIP_RUST=1 would check nothing" >&2; exit 2; }
  rust_only=true
fi
counts=()
failed=()
for skill in "${skills[@]}"; do
  script="$root/.cursor/skills/verify-stack-$skill/check.sh"
  [ -x "$script" ] || { echo "no verify skill named $skill ($script)" >&2; exit 2; }
  echo "== $skill"
  if [ "$rust_only" = true ]; then
    out=$(mktemp)
    status=0
    "$script" | tee "$out" || status=$?
    count=$(sed -n 's/^Rust: \([0-9][0-9]*\) tests passed .*/\1/p' "$out" | tail -1)
    rm -f "$out"
    if [ "$status" -ne 0 ]; then
      failed+=("$skill")
    elif [ -z "$count" ]; then
      echo "$skill ran no Rust regression list" >&2
      failed+=("$skill")
    else
      counts+=("$skill: $count")
    fi
  else
    "$script"
  fi
done
if [ "${#failed[@]}" -gt 0 ]; then
  echo "Rust regressions failed: ${failed[*]}" >&2
  exit 1
fi
if [ "$rust_only" = true ]; then
  echo "Rust regressions passed, by skill:"
  printf '  %s\n' "${counts[@]}"
fi
echo "All verification passed: ${skills[*]}"
