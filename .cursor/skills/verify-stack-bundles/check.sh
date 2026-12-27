#!/usr/bin/env bash
set -euo pipefail
skill=$(cd "$(dirname "$0")" && pwd)
. "$(git -C "$skill" rev-parse --show-toplevel)/verification/lib.sh"
verify_evidence bundles
verify_model "$skill" BundleIntegrity.tla
verify_rust_list "$skill/rust-tests.txt"
