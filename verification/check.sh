#!/usr/bin/env bash
set -euo pipefail
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
skills=("$@")
[ ${#skills[@]} -gt 0 ] || skills=(pgtemplate session snapshot endpoints bundles ports-mcp store)
for skill in "${skills[@]}"; do
  script="$root/.cursor/skills/verify-stack-$skill/check.sh"
  [ -x "$script" ] || { echo "no verify skill named $skill ($script)" >&2; exit 2; }
  echo "== $skill"
  "$script"
done
echo "All verification passed: ${skills[*]}"
