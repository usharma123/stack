#!/usr/bin/env bash
set -euo pipefail
skill=$(cd "$(dirname "$0")" && pwd)
. "$(git -C "$skill" rev-parse --show-toplevel)/verification/lib.sh"
verify_evidence ports-mcp
verify_model "$skill" PortAndMcpContract.tla FALSE.cfg
verify_rust_list "$skill/rust-tests.txt"
