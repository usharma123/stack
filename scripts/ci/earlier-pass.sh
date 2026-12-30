#!/usr/bin/env bash
# Writes to $GITHUB_OUTPUT the name under which a pass of the checked-out files is recorded, and the
# `run` that recorded it on this runner's $OS, if there is one. A merge to main and a rebase often
# leave the files as they were in a run that passed. A fork's record does not count, and if GitHub does
# not answer there is no earlier pass. AGAIN=true looks for nothing.
set -euo pipefail
name=tested-$OS-$(git rev-parse 'HEAD^{tree}')
echo "name=$name" >>"$GITHUB_OUTPUT"
[ "$AGAIN" != true ] || exit 0
run=$(gh api "repos/$GITHUB_REPOSITORY/actions/artifacts?name=$name" --jq \
  '[.artifacts[].workflow_run | select(.head_repository_id == .repository_id)][0].id // empty') || run=
if [ -n "$run" ]; then
  echo "run=$run" >>"$GITHUB_OUTPUT"
  echo "These files passed in https://github.com/$GITHUB_REPOSITORY/actions/runs/$run" | tee -a "$GITHUB_STEP_SUMMARY"
fi
