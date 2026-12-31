#!/usr/bin/env bash
# usage: scripts/release.sh build <Rust target>...
#        scripts/release.sh pack
#
# build compiles the release binary for targets that this machine can run, and runs each one through
# the npm launcher. pack makes dist/*.tgz out of the binaries of all four platforms, installs it and
# runs it, and writes its SHA256SUMS.
set -euo pipefail
cd "$(dirname "$0")/.."
version=$(sed -n 's/^  "version": "\(.*\)",$/\1/p' npm/package.json)
grep -qx "version = \"$version\"" Cargo.toml || { echo "Cargo.toml and npm/package.json name different versions" >&2; exit 1; }
grep -q -- "--branch v$version " README.md || { echo "README.md gets the examples of another version" >&2; exit 1; }
[[ "$version" != *+* ]] || { echo "npm drops the build metadata of $version" >&2; exit 1; }

expect_version() {
  local got
  got=$("$@" --version)
  [ "$got" = "stack $version" ] || { echo "$* says $got, not stack $version" >&2; exit 1; }
}

build() {
  local target platform binary run
  for target in "$@"; do
    run=()
    case "$target" in
      x86_64-unknown-linux-musl) platform=linux-x64 ;;
      aarch64-unknown-linux-musl) platform=linux-arm64 ;;
      aarch64-apple-darwin) platform=darwin-arm64 ;;
      x86_64-apple-darwin) platform=darwin-x64 run=(arch -x86_64 /bin/sh) ;;
      *) echo "no package holds a binary for $target" >&2; exit 2 ;;
    esac
    binary=npm/binaries/$platform/stack
    rustup target add "$target"
    MACOSX_DEPLOYMENT_TARGET=13.0 cargo build --locked --release --target "$target"
    mkdir -p "${binary%/*}"
    cp "target/$target/release/stack" "$binary"
    case "$platform" in
      linux-*) file -b "$binary" | grep -E 'statically linked|static-pie linked' ;;
    esac
    expect_version ${run[@]+"${run[@]}"} npm/bin/stack
    echo "$platform: $(wc -c <"$binary") bytes"
  done
}

pack() {
  local tag=${GITHUB_REF_NAME:-} platform
  [ "${GITHUB_REF_TYPE:-}" != tag ] || [ "$tag" = "v$version" ] || { echo "the tag $tag is not v$version" >&2; exit 1; }
  for platform in linux-x64 linux-arm64 darwin-x64 darwin-arm64; do chmod 755 "npm/binaries/$platform/stack"; done
  cp README.md LICENSE npm/
  rm -rf dist
  mkdir dist
  npm pack ./npm --pack-destination dist --ignore-scripts
  prefix=$(mktemp -d)
  trap 'rm -rf "$prefix"' EXIT
  npm install --global --prefix "$prefix" --ignore-scripts --no-audit --no-fund ./dist/*.tgz
  for platform in linux-x64 linux-arm64 darwin-x64 darwin-arm64; do
    cmp "npm/binaries/$platform/stack" "$prefix/lib/node_modules/@ushawarma/stack/binaries/$platform/stack"
  done
  expect_version "$prefix/bin/stack"
  (cd dist && shasum -a 256 -- *.tgz >SHA256SUMS && cat SHA256SUMS)
}

read -ra words <<<"$*"
case "${words[0]:-}" in
  build) build "${words[@]:1}" ;;
  pack) pack ;;
  *) sed -n '2,/^set/s/^# \{0,1\}//p' "$0"; exit 2 ;;
esac
