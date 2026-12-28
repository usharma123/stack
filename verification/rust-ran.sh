#!/usr/bin/env bash
# usage: verification/rust-ran.sh <junit.xml>
#
# Fails unless a Nextest run's JUnit report shows every Rust test the verify skills list as passed.
set -euo pipefail
if [ $# -ne 1 ] || ! grep -q '^</testsuites>$' "$1"; then echo "usage: $0 <junit.xml>, a complete report" >&2; exit 2; fi
root=$(git -C "$(dirname "$0")" rev-parse --show-toplevel)
lists=("$root"/.cursor/skills/verify-stack-*/rust-tests.txt)
passed=$(sed -n 's|^ *<testcase name="\([^"]*\)" classname="\([^"]*\)"[^>]*/>$|\2 \1|p' "$1")
listed=$(cat "${lists[@]}" | sed -e '/^#/d' -e '/^$/d' -e 's|^tests/\([^ ]*\)\.rs |stack::\1 |' -e 's|^src/main\.rs |stack::bin/stack |' -e '/ /!s|^|stack |' | sort -u)
missing=$(comm -23 <(echo "$listed") <(sort -u <<<"$passed"))
[ -z "$missing" ] || { printf 'listed in rust-tests.txt, but not passed in %s:\n%s\n' "$1" "$missing" >&2; exit 1; }
echo "$(wc -l <<<"$listed" | tr -d ' ') tests of ${#lists[@]} verify skills passed"
