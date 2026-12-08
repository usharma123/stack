#!/usr/bin/env bash
# Check the Store model under every config in expected.tsv, then its Rust regressions.
set -euo pipefail
skill=$(cd "$(dirname "$0")" && pwd)
. "$(git -C "$skill" rev-parse --show-toplevel)/verification/lib.sh"
verify_evidence store
verify_model "$skill" Store.tla
verify_rust_list "$skill/rust-tests.txt"
