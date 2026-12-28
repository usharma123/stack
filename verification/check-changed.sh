#!/usr/bin/env bash
# usage: verification/check-changed.sh <skill>
#
# Checks a skill's model if the skill, the runner, the workflow or any .gitattributes differs between
# the commit $BASE and HEAD. Also checks it when there is no $BASE, or when the two cannot be compared.
# Only pull requests set one: a push to main or a tag, which can be released, checks every model.
set -euo pipefail
cd "$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
skill=.cursor/skills/verify-stack-${1:?usage: check-changed.sh <skill>}
if [ -x "$skill/check.sh" ] && [ -n "${BASE:-}" ] && git fetch -q --depth=1 origin "$BASE" &&
  git diff --quiet "$BASE" HEAD -- "$skill" ':(glob)verification/*.sh' ':(glob)**/.gitattributes' .github/workflows/validate.yml; then
  echo "$1: nothing its model check reads has changed since $BASE"
  exit 0
fi
exec verification/check.sh "$1"
