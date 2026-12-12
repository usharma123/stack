---
name: verify-stack-cli
description: Build and drive the real Stack CLI and stdio MCP against isolated local fixtures to verify checkout isolation, service identity, leases, and MCP behavior.
---

## Launch

From the repo root, run `.cursor/skills/verify-stack-cli/drive.sh 3-leases` for the lease journey. The runner builds the locked debug binary, records its version and the paths of mise and jq in `doctor.log`, and drives the native suite (`tests/e2e/native.sh`) with isolated Stack and mise state (Pitchfork's too, though services run under Stack's own supervisor). The original four scenarios (`1-independent-checkouts`, `2-wrong-instance`, `3-leases`, `4-mcp`) run in order through the selected one: earlier scenarios create the checkouts and leave the service state required by later scenarios. The Pass 2 scenarios (`13-port-isolation`, `14-run-logs-cursor`, `15-mcp-eof`) use checkouts of their own and run after `1-independent-checkouts` only; `drive.sh pass2` runs all three. `6-configuration-generation`, `7-deleted-project`, `9-occupied-port`, `11-field-regressions` and `12-locale-independent-postgres` also run after `1-independent-checkouts` only (6 and 7 use its git bundle sources). Scenarios 5, 8, 10 and 16 have no case; [the feature map](features/README.md#excluded-scenarios) says why. `tests/e2e/native.sh <binary>` with no scenario runs every numbered scenario once in file-name order (`1`, `10`, `11`, … `16`, `2`, … `9`), each on the fixture the ones before it left. CI's Services job runs them through `tests/e2e/native-shards.sh dist-bin/stack`: two such runs at once that share one Stack state, shard A (1, 2, 3, 4, 5, 6, 7, 11, 13, which run `gc` or delete or move checkouts) and shard B (every other scenario), each in file-name order, with 3 and 7 run only while B is between scenarios; on its Linux entries it starts an OCI registry in Docker for scenario 5, which is reported as skipped on macOS, where `STACK_E2E_REGISTRY` is unset. Each CLI call is a separate process. Readiness comes from the scenario's `stack up --json` and subsequent verified execution or service checks. Scenarios 14 and 15 bound their client calls and waits, mostly with `within` and `eventually` from `tests/e2e/assert.sh`; 14's cursor reads keep a deadline of their own. Each starts a client in the background directly (14 `logs --follow`, 15 `stack mcp` reading a FIFO), tracks it with the rest of what it started (`track`, `track_pids`), and stops them on exit; `tests/harness.test.mjs` drives both against a `stack` that stalls to check that they fail in time, say what stalled and leave nothing running.

## Doctor

The runner runs no `stack doctor`. `doctor.log` records the binary's `--version`, the paths of mise and jq, and the scenario argument; if either tool is missing, the runner stops there with status 1 and no message of its own. See `source.log` for the base commit and any working-tree changes. The checks are the native harness's: before any scenario it exits unless mise and jq are on PATH and nothing listens on localhost port 5432. Use a host with the fixture port available. Run native scenarios serially on one host. Each fresh fixture starts with an empty mise cache and may need network access to install the locked tools.

## Drive

Use [the feature map](features/README.md) to choose the scenario argument. The shell scenarios perform the actual CLI calls and use JSON, real service queries, and process checks as assertions. The MCP scenario sends JSON-RPC to the binary over stdin.

## Evidence

The wrapper prints an absolute evidence directory under `target/verification/cli.*`. It keeps the doctor output, scenario transcript, snapshots of the fixture output after each scenario, and scenario results with the exit status conveyed by the wrapper. Each snapshot contains the output files accumulated so far, with the latest contents of files overwritten during the run. The scenario scripts contain the exact commands and assert their side effects. When investigating failures, inspect the retained fixture path printed by the native harness for the per-command JSON and other files.

## Cleanup

The native harness stops the fixture apps (and with them each checkout's Stack supervisor) on exit, and an isolated Pitchfork supervisor only if a fixture pinned Pitchfork. A passing run removes the fixture directory. A failed run preserves it after teardown for diagnosis. The evidence directory lives outside the fixture and survives both outcomes.

## Helpers

`.cursor/skills/verify-stack-cli/drive.sh <scenario>` wraps `tests/e2e/native.sh`; `CARGO` (e.g. `CARGO="cargo +1.93.1"`) chooses the toolchain that builds the binary and `CARGO_BUILD_JOBS` bounds the build. Use `/maintain-verification-skill` when updating the map for a changed CLI.
