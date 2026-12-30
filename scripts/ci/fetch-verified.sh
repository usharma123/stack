#!/usr/bin/env bash
# Fetches one file from the first of the URLs that has it with this SHA-256.
set -euo pipefail
[ $# -ge 3 ] || { echo "usage: $0 SHA256 OUTPUT URL..." >&2; exit 2; }
want=$1 out=$2
shift 2
[[ "$want" =~ ^[0-9a-f]{64}$ ]] || { echo "not a SHA-256: $want" >&2; exit 2; }
for url in "$@"; do
  case "$url" in https://*) ;; *) echo "not an HTTPS URL: $url" >&2; exit 2 ;; esac
done

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

if [ -e "$out" ]; then
  got=$(sha256 "$out")
  [ "$got" = "$want" ] || { echo "$out has SHA-256 $got, not the pinned $want; delete it to download it again" >&2; exit 1; }
  exit 0
fi
mkdir -p "$(dirname "$out")"
partial=$(mktemp "$out.XXXXXX")
trap 'rm -f "$partial"' EXIT
for url in "$@"; do
  curl --proto '=https' --tlsv1.2 --connect-timeout 10 --max-time 300 --retry 3 --retry-delay 5 \
    --retry-max-time 900 -fsSL -o "$partial" "$url" || { echo "no answer from $url" >&2; continue; }
  got=$(sha256 "$partial")
  [ "$got" != "$want" ] || { mv "$partial" "$out"; exit 0; }
  echo "$url has SHA-256 $got, not the pinned $want" >&2
done
exit 1
