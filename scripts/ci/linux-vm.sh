#!/usr/bin/env bash
# shellcheck disable=SC2329
# usage: scripts/ci/linux-vm.sh [<commit>]
#
# Checks one local commit (HEAD by default) on a Boat VM: clippy, the Rust suite and the Node tests.
# Prints what failed and how long each step took, and exits 0 only if all of them passed.
#
# Only what git tracks in the commit is sent, as a difference from the commit the VM already holds,
# with this script as last committed. The VM keeps its build. A stopped VM is resumed, and is stopped
# again at the end unless STACK_VM_KEEP=1. One run at a time on a VM: a second one waits, on this
# machine and on the VM. Name another VM to run at the same time. The VM also stops itself after an hour. A new VM needs no preparation: the first run
# installs what is missing and builds everything.
#
#   STACK_VM        name of the VM (stack-suite)
#   STACK_VM_WIDTH  tests at once (32)
set -euo pipefail

check() {
  local commit=$1 tree=$2 width=$3 held=$4 patch=$5 logs="$HOME/logs/lane" failed=0 names=() pids=() i
  PATH="$HOME/bin:/usr/local/cargo/bin:$(echo "$HOME"/.nvm/versions/node/*/bin):$PATH"
  export PATH
  export CARGO_PROFILE_DEV_DEBUG=line-tables-only
  mkdir -p "$logs" "$HOME/bin"
  git init -q "$HOME/stack"
  cd "$HOME/stack"
  git read-tree --reset -u "$held"
  git clean -ffdxq -e /target
  zcat "$patch" | git apply --index --allow-empty --whitespace=nowarn
  [ "$(git write-tree)" = "$tree" ] || { echo "the VM's files are not those of $commit" >&2; return 2; }
  git -c user.name=lane -c user.email=lane@localhost commit -q --allow-empty -m "$commit"

  step() {
    local name=$1 start=$SECONDS status=0
    shift
    "$@" >"$logs/$name.log" 2>&1 || status=$?
    printf '%-7s %-5s %4ds\n' "$name" "$([ "$status" = 0 ] && echo ok || echo FAIL)" $((SECONDS - start))
    [ "$status" = 0 ] || tail -c 20000 "$logs/$name.log"
    return "$status"
  }
  tools() {
    cargo +1.93.1 clippy --version || rustup toolchain install 1.93.1 --profile minimal --component clippy
    scripts/ci/fetch-verified.sh https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-x86_64-unknown-linux-musl.tar.gz \
      521c5f790ed07ee69d0a88403d9d86a8c8ab27977f12fc73f22aa4e7e14a0f71 "$HOME/bin/nextest-0.9.152.tgz" &&
      tar -xzf "$HOME/bin/nextest-0.9.152.tgz" -C "$HOME/bin"
  }
  background() { step "$@" & names+=("$1") pids+=($!); }

  step tools tools || return 1
  background clippy env CARGO_TARGET_DIR=target/clippy cargo +1.93.1 clippy --locked --all-targets -- -D warnings
  background node node --test --test-reporter=dot tests/*.test.mjs
  background build cargo +1.93.1 nextest run --locked --all-targets --profile ci --no-run
  for i in "${!pids[@]}"; do wait "${pids[$i]}" || failed=1; done
  step rust cargo +1.93.1 nextest run --locked --all-targets --profile ci --no-tests=fail \
    --test-threads "$width" --status-level none --final-status-level fail --failure-output final || failed=1
  grep -E '^ +Summary' "$logs/rust.log" || true
  return "$failed"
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
  local commit=$1 name=${STACK_VM:-stack-suite} state held run status=0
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
  on_vm "flock /home/user/lane.lock bash $run.sh --on-vm $commit $(git rev-parse "$commit^{tree}") ${STACK_VM_WIDTH:-32} $held $run.patch.gz; status=\$?; rm -f $run.*; exit \$status" || status=$?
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
