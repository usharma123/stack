#!/usr/bin/env bash
set -euo pipefail
mode=${1-}
case "$mode" in pinned|latest) ;; *) echo "usage: $0 pinned|latest" >&2; exit 2 ;; esac
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

CARGO_DENY_VERSION=0.20.2
ADVISORY_DB_COMMIT=9af89d8dc6de67777f9d58b78106c8add835ea2b
ADVISORY_DB_URL=https://github.com/rustsec/advisory-db
ADVISORY_DB_DIR=advisory-db-3157b0e258782691
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) asset=x86_64-unknown-linux-musl sha=9f12ed4c49936e09b48bf862b595cde2fe64fcbd9d74dfacac6131ca824c8d5f ;;
  Darwin-arm64) asset=aarch64-apple-darwin sha=fe67d82a10d8597a3549364cb733a3f9cc1bfff9031b7ae46384a9f2a72090c3 ;;
  *) echo "no pinned cargo-deny for $(uname -sm)" >&2; exit 2 ;;
esac

tools="$root/target/ci-tools"
archive="$tools/cargo-deny-$CARGO_DENY_VERSION-$asset.tar.gz"
"$root/scripts/ci/fetch-verified.sh" \
  "https://github.com/EmbarkStudios/cargo-deny/releases/download/$CARGO_DENY_VERSION/cargo-deny-$CARGO_DENY_VERSION-$asset.tar.gz" "$sha" "$archive"
work=$(mktemp -d "${TMPDIR:-/tmp}/stack-deny.XXXXXX")
trap 'rm -rf "$work"' EXIT
tar -xzf "$archive" -C "$work" --strip-components 1 "cargo-deny-$CARGO_DENY_VERSION-$asset/cargo-deny"
"$work/cargo-deny" --version

read -r -a cargo <<<"${CARGO:-cargo}"
"${cargo[@]}" metadata --locked --format-version 1 >"$work/metadata.json"
deny=(env -u CARGO)
if [ ${#cargo[@]} -eq 2 ] && [[ "${cargo[1]}" == +* ]]; then deny+=(RUSTUP_TOOLCHAIN="${cargo[1]#+}"); fi
deny+=("$work/cargo-deny")

dbs="$tools/advisory-dbs-$mode"
case "$dbs" in *\"*|*\|*|*\\*|*\&*) echo "cannot substitute $dbs as the advisory database path" >&2; exit 2 ;; esac
grep -q '^db-path = ' deny.toml || { echo 'deny.toml has no db-path line to replace' >&2; exit 1; }
sed "s|^db-path = .*|db-path = \"$dbs\"|" deny.toml >"$work/deny.toml"
db="$dbs/$ADVISORY_DB_DIR"

git_vars=$(git rev-parse --local-env-vars)
while IFS= read -r git_var; do unset "$git_var"; done <<<"$git_vars"
if [ "$mode" = pinned ]; then
  if [ "$(git -C "$db" rev-parse HEAD 2>/dev/null)" != "$ADVISORY_DB_COMMIT" ]; then
    rm -rf "$db"
    mkdir -p "$db"
    git -C "$db" init -q
    git -C "$db" -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=60 fetch -q --depth 1 "$ADVISORY_DB_URL" "$ADVISORY_DB_COMMIT"
    git -C "$db" checkout -q --detach FETCH_HEAD
  fi
  [ "$(git -C "$db" rev-parse HEAD)" = "$ADVISORY_DB_COMMIT" ] || { echo "advisory database is not at $ADVISORY_DB_COMMIT" >&2; exit 1; }
  [ -z "$(git -C "$db" status --porcelain)" ] || { echo "the advisory database at $db was modified; delete it" >&2; exit 1; }
  echo "RustSec advisory database: $ADVISORY_DB_COMMIT ($(git -C "$db" show -s --format=%cI HEAD))"
  "${deny[@]}" --offline --config "$work/deny.toml" --metadata-path "$work/metadata.json" check --show-stats --allow yanked --allow index-failure
else
  "${deny[@]}" --config "$work/deny.toml" --metadata-path "$work/metadata.json" check --show-stats advisories
  echo "RustSec advisory database checked: $(git -C "$db" rev-parse HEAD) ($(git -C "$db" show -s --format=%cI HEAD))"
fi
