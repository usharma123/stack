---
name: verify-stack-cli
description: Build and drive the real Stack CLI and stdio MCP against isolated local fixtures to verify checkout isolation, service identity, leases, and MCP behavior.
---

## Launch

From the repository root, run `.cursor/skills/verify-stack-cli/drive.sh 3-leases` to exercise session leases. The driver builds the locked debug binary and calls `tests/e2e/native.sh` with a disposable home, store, state and cache. Each CLI invocation is a fresh process.

Scenarios 1 through 4 run in sequence up to the one requested. The others run after scenario 1, which sets up the Git sources and installs the shared tools. Use `drive.sh pass2` for scenarios 13 through 15 together. The [feature map](features/README.md) lists the commands and how to run the separate registry scenario.

## Doctor

Check `doctor.log` for the binary version, jq path and requested scenario. `source.log` records the commit and working tree. A missing jq stops the driver before it launches the fixture. Leave localhost port 5432 free and run one driver at a time. The fixture needs network access to fetch locked releases.

## Drive

Use [the feature map](features/README.md) to choose the scenario argument. The shell scenarios perform the actual CLI calls and use JSON, real service queries, and process checks as assertions. The MCP scenario sends JSON-RPC to the binary over stdin.

## Evidence

The wrapper prints an absolute evidence directory under `target/verification/cli.*`. It keeps the doctor output, scenario transcript, snapshots of the fixture output after each scenario, and scenario results with the exit status conveyed by the wrapper. Each snapshot contains the output files accumulated so far, with the latest contents of files overwritten during the run. The scenario scripts contain the exact commands and assert their side effects. When investigating failures, inspect the retained fixture path printed by the native harness for the per-command JSON and other files.

## Cleanup

The native harness stops the fixture apps (and with them each checkout's Stack supervisor) on exit. A passing run removes the fixture directory. A failed run preserves it after teardown for diagnosis. The evidence directory lives outside the fixture and survives both outcomes.

## Helpers

`.cursor/skills/verify-stack-cli/drive.sh <scenario>` wraps `tests/e2e/native.sh`; `CARGO` (e.g. `CARGO="cargo +1.93.1"`) chooses the toolchain that builds the binary and `CARGO_BUILD_JOBS` bounds the build. Use `/maintain-verification-skill` when updating the map for a changed CLI.
