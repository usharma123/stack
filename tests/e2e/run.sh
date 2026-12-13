#!/usr/bin/env bash
# End-to-end tests against Stack's own runtime and service supervisor and a local OCI registry, in
# Docker: the releases each scenario locks are downloaded into the container's store. Needs the
# eval base image (eval/images/Dockerfile.base, tagged ev-base) and Docker. Run from the repo root.
# For the same scenarios on the host (macOS or Linux), see tests/e2e/native.sh.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
docker run --rm -v "$root":/src -v stack-cargo-registry:/usr/local/cargo/registry -w /src \
  -e CARGO_TARGET_DIR=/src/target/linux rust:1-bookworm cargo build --release
docker rm -f stack-e2e stack-e2e-reg >/dev/null 2>&1 || true
docker run -d --init --name stack-e2e -v "$root/examples":/examples:ro \
  -v "$root/target/linux/release":/opt/stack:ro ev-base sleep infinity >/dev/null
docker run -d --name stack-e2e-reg --network container:stack-e2e registry:2 >/dev/null
trap 'docker rm -f stack-e2e stack-e2e-reg >/dev/null' EXIT
docker cp "$root/tests/e2e/assert.sh" stack-e2e:/tmp/stack-e2e-assert.sh
docker cp "$root/tests/e2e/loopback_http.py" stack-e2e:/tmp/loopback_http.py
docker exec stack-e2e bash -c 'mkdir -p /srv && chown agent /srv'
count=0
for t in "$root"/tests/e2e/[0-9]*-*.sh; do
  echo "=== $(basename "$t")"
  docker cp "$t" stack-e2e:/tmp/t.sh
  docker exec -u agent stack-e2e bash /tmp/t.sh
  count=$((count + 1))
done

echo "All $count end-to-end scenarios passed their assertions."
