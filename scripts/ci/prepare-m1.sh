#!/usr/bin/env bash
# Provision the real fnox pin next to the service-releases.sh fixture.
# Keep downloads out of the test and the shared PostgreSQL / Valkey setup.
set -euo pipefail
dir=$(cd "${STACK_TEST_RELEASES:?}/.." && pwd -P)
test -x "${STACK_TEST_BINARY:?}"
test -f "$dir/project/stack.lock"
mkdir -p "$dir/m1"
cp "$(dirname "$0")/../../tests/security_m1/project.toml" "$dir/m1/stack.toml"
stack() {
  env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin HOME="$dir/home" LANG=C \
    STACK_STATE_DIR="$dir/state" STACK_DATA_DIR="$dir/data" STACK_CACHE_DIR="$dir/cache" \
    "$STACK_TEST_BINARY" -C "$dir/m1" --quiet "$@"
}
stack compile >/dev/null
stack install >/dev/null
