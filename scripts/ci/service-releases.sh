#!/usr/bin/env bash
# Install the PostgreSQL and Valkey releases a `postgres` and `redis` project locks, with the
# given Stack binary, into a store of this script's own, and copy each release out for the Rust
# tests that run real servers (tests/worktree_isolation.rs, tests/pg_template_preset.rs):
#   scripts/ci/service-releases.sh <stack-binary> <directory>
# <directory> must not exist. Stack's state, data and cache, the fixture project and its HOME
# all live inside it. Each release is copied to <directory>/releases/<tool>/<version>/ (bin,
# lib, share, ...), a real directory per release: releases/postgres/17.x and releases/valkey/8.x
# (whose bin also holds redis-server and redis-cli). The tests find them through
# STACK_TEST_RELEASES=<directory>/releases.
set -euo pipefail
[ $# -eq 2 ] || { echo "usage: $0 <stack-binary> <directory>" >&2; exit 2; }
binary="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
[ -x "$binary" ] || { echo "$binary is not executable" >&2; exit 2; }
[ ! -e "$2" ] || { echo "$2 already exists" >&2; exit 2; }
mkdir -p "$2"
dir=$(cd "$2" && pwd -P)
project="$dir/project"
mkdir -p "$project" "$dir/home"
cat >"$project/stack.toml" <<'TOML'
[services.postgres]
preset = "postgres"
version = "17"

[services.redis]
preset = "redis"
version = "8"
TOML
env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$dir/home" git -C "$project" init -q
stack() {
  env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$dir/home" LANG=C \
    STACK_STATE_DIR="$dir/state" STACK_DATA_DIR="$dir/data" STACK_CACHE_DIR="$dir/cache" \
    "$binary" -C "$project" "$@"
}
stack --quiet compile >/dev/null
stack --json install >"$dir/install.json"
jq -e '.ok' "$dir/install.json" >/dev/null || { cat "$dir/install.json" >&2; exit 1; }
# release TOOL PROGRAM: copy the store entry whose bin holds PROGRAM to releases/TOOL/<version>.
release() {
  local version root
  version=$(jq -r --arg t "$1" '.data.versions[] | select(.tool == $t) | .resolved' "$dir/install.json")
  [ -n "$version" ] && [ "$version" != null ] || { echo "the lock pins no $1" >&2; exit 1; }
  root=$(stack exec -- sh -c "dirname \"\$(dirname \"\$(command -v $2)\")\"" 2>/dev/null)
  case "$root" in "$dir/data/store/$1/"*) ;; *) echo "$2 is not in the store: $root" >&2; exit 1 ;; esac
  mkdir -p "$dir/releases/$1"
  cp -R "$root" "$dir/releases/$1/$version"
  echo "$1 $version: $dir/releases/$1/$version"
}
release postgres postgres
release valkey valkey-server
