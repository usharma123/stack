#!/usr/bin/env bash
# usage: scripts/ci/setup.sh <step>...
#
# Installs what the named steps of check.sh need: Rust from rust-toolchain.toml and tools pinned by
# SHA-256 in target/ci-tools/bin, where check.sh finds them. A tool already there from the same archive
# is kept. Linux also needs sudo, for the musl compiler that builds the C code of a static binary.
set -euo pipefail
cd "$(dirname "$0")/../.."
tools=target/ci-tools
platform=$(uname -s)-$(uname -m)
mkdir -p "$tools/bin"

unpack() {
  local name=$1 url=$2 sha=$3
  [ "$(cat "$tools/bin/$name.sha256" 2>/dev/null)" != "$sha" ] || return 0
  rm -f "$tools/bin/$name.sha256"
  scripts/ci/fetch-verified.sh "$sha" "$tools/$sha" "$url"
  rm -rf "$tools/unpacked"
  mkdir "$tools/unpacked"
  tar -xf "$tools/$sha" -C "$tools/unpacked"
  find "$tools/unpacked" -type f -name "$name" -exec mv {} "$tools/bin/$name" \;
  rm -r "$tools/unpacked"
  test -x "$tools/bin/$name"
  echo "$sha" >"$tools/bin/$name.sha256"
}

unsupported() { echo "no pinned $1 for $platform" >&2; exit 2; }

rust() { rustup toolchain install --no-self-update; }

musl() {
  local arch file package shas version=1.2.4-2
  case "$platform" in
    Darwin-*) return ;;
    Linux-x86_64)
      arch=amd64
      shas=(9f0883c20b4b746e05e947bafd99cb933f5494ffaaa6fcd360cbe1fbcf264883
        4b451ecb6a0f8469883058cf22a807f3bd9cc16d115cc08b7efc35fe8eb44db2
        46c01d212d3eb3a1322693089037f0a5c92383a089d39c392db3c86c19ffb229) ;;
    Linux-aarch64)
      arch=arm64
      shas=(79a04df7e8f54c74720ad474c04966204c03370654f4a43bec2968e80821e39f
        56e4fa8e6fcd2825ca9e262e8807d2038d4a0e91274bd51fce1653b219f5ae92
        0ecd1f97fd8cf6727d492c6a7515e44a5a905f5af123fc90f35f954cabc50d60) ;;
    *) unsupported musl ;;
  esac
  rustup target add "$(uname -m)-unknown-linux-musl"
  ! command -v musl-gcc >/dev/null || return 0
  for package in musl musl-dev musl-tools; do
    file=${package}_${version}_$arch.deb
    scripts/ci/fetch-verified.sh "${shas[0]}" "$tools/$package.deb" \
      "https://snapshot.ubuntu.com/ubuntu/20250101T000000Z/pool/universe/m/musl/$file" \
      "https://launchpad.net/ubuntu/+archive/primary/+files/$file"
    shas=("${shas[@]:1}")
  done
  sudo dpkg -i "$tools"/musl.deb "$tools"/musl-dev.deb "$tools"/musl-tools.deb
}

nextest() {
  local asset sha
  case "$platform" in
    Linux-x86_64) asset=x86_64-unknown-linux-musl sha=521c5f790ed07ee69d0a88403d9d86a8c8ab27977f12fc73f22aa4e7e14a0f71 ;;
    Darwin-arm64) asset=universal-apple-darwin sha=2fadf57df4243e691f088ee3bff4f4ab9af16da0c95a1db84b5cb1685e098a76 ;;
    *) unsupported nextest ;;
  esac
  unpack cargo-nextest "https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-$asset.tar.gz" "$sha"
}

deny() {
  local asset sha
  case "$platform" in
    Linux-x86_64) asset=x86_64-unknown-linux-musl sha=9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f ;;
    Darwin-arm64) asset=aarch64-apple-darwin sha=fe67d82a10d8597a3549364cb733a3f9cc1bfff9031b7ae46384a9f2a72090c3 ;;
    *) unsupported cargo-deny ;;
  esac
  unpack cargo-deny "https://github.com/EmbarkStudios/cargo-deny/releases/download/0.20.2/cargo-deny-0.20.2-$asset.tar.gz" "$sha"
}

uv() {
  local asset sha
  case "$platform" in
    Linux-x86_64) asset=x86_64-unknown-linux-musl sha=58ccf5f1792b8a5a88d01bc910ea131a8b3db4a319a17ad5fad75e0845a3e271 ;;
    Darwin-arm64) asset=aarch64-apple-darwin sha=5aeca67f2283f75235de40d0bd9c0a5bbc5fce23b6d48b3bf9fa1b2db08382ca ;;
    *) unsupported uv ;;
  esac
  unpack uv "https://github.com/astral-sh/uv/releases/download/0.13.9/uv-$asset.tar.gz" "$sha"
}

linters() {
  local actionlint zizmor shellcheck shas
  case "$platform" in
    Linux-x86_64)
      actionlint=linux_amd64 zizmor=x86_64-unknown-linux-gnu shellcheck=linux.x86_64
      shas=(8aca8db96f1b94770f1b0d72b6dddcb1ebb8123cb3712530b08cc387b349a3d8
        bb110cc765eca9cd7efb2e284a956be5974c60027b0970f16397d86208a9957b
        8c3be12b05d5c177a04c29e3c78ce89ac86f1595681cab149b65b97c4e227198) ;;
    Darwin-arm64)
      actionlint=darwin_arm64 zizmor=aarch64-apple-darwin shellcheck=darwin.aarch64
      shas=(aba9ced2dee8d27fecca3dc7feb1a7f9a52caefa1eb46f3271ea66b6e0e6953f
        6efed18c4539a663fd3c851a2be9533fd8456c4e646d9416206da059154a0d3c
        56affdd8de5527894dca6dc3d7e0a99a873b0f004d7aabc30ae407d3f48b0a79) ;;
    *) unsupported linters ;;
  esac
  unpack actionlint "https://github.com/rhysd/actionlint/releases/download/v1.7.12/actionlint_1.7.12_$actionlint.tar.gz" "${shas[0]}"
  unpack zizmor "https://github.com/zizmorcore/zizmor/releases/download/v1.32.0/zizmor-$zizmor.tar.gz" "${shas[1]}"
  unpack shellcheck "https://github.com/koalaman/shellcheck/releases/download/v0.11.0/shellcheck-v0.11.0.$shellcheck.tar.xz" "${shas[2]}"
}

read -ra steps <<<"$*"
for step in "${steps[@]}"; do
  case "$step" in
    workflows) linters ;;
    format) rust ;;
    dependencies) rust; deny ;;
    advisories) rust; deny; uv ;;
    python) uv ;;
    clippy | build | door) rust; musl ;;
    rust) rust; musl; nextest ;;
    *) echo "unknown step: $step" >&2; exit 2 ;;
  esac
done
