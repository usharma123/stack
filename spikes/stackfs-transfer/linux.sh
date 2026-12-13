#!/usr/bin/env bash
# Only 'prepare' fetches dependencies. Neither the builder nor the worker has a network.
set -euo pipefail
cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="$PWD/target" CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2
dir=$CARGO_TARGET_DIR/stackfs66
mkdir -p "$dir"
[ "$#" -eq 1 ] || { echo "expected exactly one mode" >&2; exit 2; }
case ${1-} in
  prepare|smoke|benchmark) ;;
  *) echo "usage: $0 prepare | smoke | benchmark" >&2; exit 2 ;;
esac

# Resolve once. Refuse TCP and SSH contexts, even for dependency preparation.
endpoint=${DOCKER_HOST:-$(docker context inspect --format '{{.Endpoints.docker.Host}}')}
case "$endpoint" in
  unix:///*) test -S "${endpoint#unix://}" ;;
  *) echo "a running local Docker engine on a Unix socket is required" >&2; exit 1 ;;
esac
unset DOCKER_CONTEXT DOCKER_HOST
local_docker() { docker --host "$endpoint" "$@"; }
image=$(local_docker image inspect rust:1.93.1-bookworm --format '{{.Id}}')
case $(local_docker image inspect "$image" --format '{{.Os}}-{{.Architecture}}') in
  linux-arm64) platform=linux-arm64 ;;
  linux-amd64) platform=linux-x64 ;;
  *) echo "unsupported image" >&2; exit 1 ;;
esac

job=$(mktemp -d "$dir/job.XXXXXXXX")
cleanup() {
  if [ -s "$job/cid" ]; then
    local_docker rm -f "$(cat "$job/cid")" >/dev/null 2>&1 || true
  fi
  rm -rf "$job"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM
container() {
  local_docker run --rm --init --pull=never --cidfile "$job/cid" \
    --name "stackfs66-${job##*/}-$1" --cpus=2 --pids-limit=256 --memory=2g "${@:2}"
  rm "$job/cid"
}

if [ "$1" = prepare ]; then
  # No mounts, keys, source or fixtures in the download container. No package services started.
  archive=postgresql-17.12-$platform.tar.gz
  read -r sha _ < "tests/fixtures/runtime/stack-binaries/postgres-17.12/$archive.sha256"
  # shellcheck disable=SC2016 # The inner shell gets the asset and its digest as arguments.
  container deps "$image" bash -euc '
    install -d -o _apt /downloads && cd /downloads
    sed -i s,http://deb.debian.org,https://deb.debian.org,g /etc/apt/sources.list.d/debian.sources
    apt-get -o APT::Update::Error-Mode=any -o Acquire::Retries=2 update >&2
    apt-get download openssh-server openssh-client rsync libpopt0 libwrap0 libssl3 >&2
    curl -q --proto "=https" --connect-timeout 10 --max-time 180 --retry 2 -fsSL \
      "https://github.com/usharma123/stack-binaries/releases/download/postgres-17.12/$1" -o postgres.tar.gz
    echo "$2  postgres.tar.gz" | sha256sum -c - >&2
    tar -cf - ./*.deb postgres.tar.gz
  ' prepare "$archive" "$sha" > "$job/deps.tar"
  mv "$job/deps.tar" "$dir/deps.tar"
  exit 0
fi

test -s "$dir/deps.tar" || { echo "run $0 prepare first" >&2; exit 1; }
# Build from the assigned checkout. The offline builder sees only compiler inputs.
if ! cmp -s Cargo.lock "$dir/vendored.lock" || [ ! -d "$dir/vendor" ]; then
  cargo +1.93.1 vendor --offline --locked --quiet --no-delete "$dir/vendor" >/dev/null
  cp Cargo.lock "$dir/vendored.lock"
fi
mkdir -p "$dir/build"
container build --network=none --user "$(id -u):$(id -g)" -w /build \
  -e CARGO_BUILD_JOBS=2 -e RUST_TEST_THREADS=2 -e CARGO_PROFILE_DEV_DEBUG=0 \
  -e CARGO_INCREMENTAL=0 -e CARGO_TARGET_DIR=/out \
  -v "$dir/build:/out" -v "$dir/vendor:/vendor:ro" \
  -v "$PWD/src:/build/src:ro" -v "$PWD/Cargo.toml:/build/Cargo.toml:ro" \
  -v "$PWD/Cargo.lock:/build/Cargo.lock:ro" -v "$PWD/docs/user/agents.md:/build/docs/user/agents.md:ro" \
  "$image" cargo build --bin stack --offline --locked \
  --config 'source.crates-io.replace-with="vendor"' --config 'source.vendor.directory="/vendor"'

# Fixed allow-list. No checkout, home, host paths, agent socket or host ports on the worker.
inputs() {
  python3 - "$dir/deps.tar" "$dir/build/debug/stack" \
    spikes/stackfs-transfer/{boot.sh,capture.py,worker.py,database.py,bench.py,test_spike.py} <<'PY'
from pathlib import Path
import sys, tarfile
with tarfile.open(fileobj=sys.stdout.buffer, mode="w|") as tar:
    for path in map(Path, sys.argv[1:]):
        if path.is_symlink() or not path.is_file():
            raise SystemExit("expected regular worker input")
        entry = tarfile.TarInfo(path.name)
        entry.size = path.stat().st_size
        with path.open("rb") as src:
            tar.addfile(entry, src)
PY
}
# shellcheck disable=SC2016 # Only the inner shell expands its own argument.
inputs |
  container worker -i --network=none "$image" bash -euc '
    mkdir /lab && cd /lab
    tar -xf -
    exec timeout 20m bash boot.sh "$1"
  ' worker "$1"
