#!/usr/bin/env bash
# usage: verification/changed.sh
#
# Prints the skills whose model has to be checked, as a JSON list: those that differ between the
# commit $BASE and HEAD, or all of them if the runner, the workflow or any .gitattributes differs,
# if there is no $BASE, or if the two cannot be compared. Only pull requests set one: a push to main
# or a tag, which can be released, checks every model.
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
same() { git diff --quiet "$BASE" HEAD -- "$@"; }
if [ -n "${BASE:-}" ] && git fetch -q --depth=1 origin "$BASE" &&
  same ':(glob)verification/*.sh' ':(glob)**/.gitattributes' .github/workflows/validate.yml; then all=false; else all=true; fi
for check in .cursor/skills/verify-stack-*/check.sh; do
  skill=${check%/check.sh}
  if [ "$all" = true ] || ! same "$skill"; then echo "${skill##*/verify-stack-}"; fi
done | jq -Rnc '[inputs]'
