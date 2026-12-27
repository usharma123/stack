#!/usr/bin/env bash
set -euo pipefail
skill=$(cd "$(dirname "$0")" && pwd)
. "$(git -C "$skill" rev-parse --show-toplevel)/verification/lib.sh"
verify_evidence endpoints
verify_model "$skill" EndpointWithholding.tla
verify_rust_list "$skill/rust-tests.txt"
