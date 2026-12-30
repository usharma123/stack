#!/usr/bin/env bash
# shellcheck disable=SC2329
# usage: scripts/ci/linux-vm.sh [<commit>]
#
# Runs the steps of CI's Linux job (scripts/ci/check.sh) on one local commit, HEAD by default, on a
# Boat VM. Prints what failed and how long each step took, and exits 0 only if all of them passed.
#
# Only what git tracks in the commit is sent, as a difference from the commit the VM already holds,
# with this script as last committed. The VM keeps its build. A stopped VM is resumed, and is stopped
# again at the end unless STACK_VM_KEEP=1. One run at a time on a VM: a second one waits, on this
# machine and on the VM. Name another VM to run at the same time. The VM also stops itself after an
# hour. A new VM needs no preparation: the first run installs what is missing and builds everything.
#
#   STACK_VM        name of the VM (stack-suite)
#   STACK_VM_STEPS  the steps to run (those of the Linux job in the commit's own ci.yml)
set -euo pipefail

check() {
  local commit=$1 tree=$2 held=$3 patch=$4 steps=$5
  PATH="/usr/local/cargo/bin:$HOME/.cargo/bin:$PATH"
  export PATH
  git init -q "$HOME/stack"
  cd "$HOME/stack"
  git read-tree --reset -u "$held"
  git clean -ffdxq -e /target
  zcat "$patch" | git apply --index --allow-empty --whitespace=nowarn
  [ "$(git write-tree)" = "$tree" ] || { echo "the VM's files are not those of $commit" >&2; return 2; }
  git -c user.name=lane -c user.email=lane@localhost commit -q --allow-empty -m "$commit"
  scripts/ci/setup.sh "$steps" >"$HOME/setup.log" 2>&1 || { cat "$HOME/setup.log"; return 1; }
  scripts/ci/check.sh "$steps" 2>&1 | tail -c 60000
}

on_vm() {
  "$boat" exec "$id" --json --stream --timeout 2400 "$1" |
    jq --unbuffered -rj 'select(.type == "stdout" or .type == "stderr").data'
}

finish() {
  rm -f "$patch" "${runner:-}"
  [ "${STACK_VM_KEEP:-}" = 1 ] || "$boat" stop "$id" --json >/dev/null
}

send() {
  local commit=$1 name=${STACK_VM:-stack-suite} state steps held run status=0
  local jobs='on = YAML.load(STDIN.read)["jobs"]["check"]["strategy"]["matrix"]["include"].select { |job| job["os"].start_with?("ubuntu") }
    puts on[0]["steps"] if on.size == 1'
  steps=${STACK_VM_STEPS:-$(git show "$commit:.github/workflows/ci.yml" | ruby -ryaml -e "$jobs" 2>/dev/null || true)}
  [ -n "$steps" ] || { echo "the ci.yml of $commit does not name the steps of one Linux job" >&2; return 2; }
  boat=${BOAT:-$(command -v boat || echo "$HOME/.ascii/bin/boat")}
  while read -r id state < <("$boat" list --all --json | jq -r --arg name "$name" '.sandboxes[] | select(.name == $name) | "\(.id) \(.state)"') && [ "$state" = stopping ]; do sleep 1; done
  [ -n "${id:-}" ] || { echo "no Boat VM is named $name; make one: boat new --name $name --personal --no-env --ttl 3600" >&2; return 2; }
  patch=$(mktemp)
  trap finish EXIT
  if [ "$state" = stopped ]; then
    "$boat" resume "$id" --no-env --ttl 3600 --json >/dev/null
  else
    "$boat" extend "$id" --ttl 3600 --json >/dev/null
  fi
  held=$(on_vm "git -C stack rev-parse -q --verify 'HEAD^{tree}' 2>/dev/null || true")
  git cat-file -e "${held:-none}" 2>/dev/null || held=$(git hash-object -t tree /dev/null)
  git diff --binary --full-index "$held" "$commit" | gzip >"$patch"
  runner=$(mktemp)
  git -C "$(dirname "$0")" show "HEAD:./$(basename "$0")" >"$runner"
  run=/home/user/lane-$(basename "$patch")
  "$boat" scp "$patch" "$id:$run.patch.gz" >/dev/null 2>&1
  "$boat" scp "$runner" "$id:$run.sh" >/dev/null 2>&1
  printf '%-7s %-5s %4ds\n' ready ok "$SECONDS"
  on_vm "flock /home/user/lane.lock bash $run.sh --on-vm $commit $(git rev-parse "$commit^{tree}") $held $run.patch.gz '$steps'; status=\$?; rm -f $run.*; exit \$status" || status=$?
  echo "$([ "$status" = 0 ] && echo passed || echo FAILED) $(git rev-parse --short "$commit") in ${SECONDS}s"
  return "$status"
}

main() {
  local commit
  if [ "${1:-}" = --on-vm ]; then
    shift
    check "$@"
    return
  fi
  commit=$(git rev-parse --verify "${1:-HEAD}^{commit}")
  exec 9>"$HOME/.ascii/stack-vm-${STACK_VM:-stack-suite}.lock"
  lockf 9
  send "$commit"
}

main "$@"
exit
