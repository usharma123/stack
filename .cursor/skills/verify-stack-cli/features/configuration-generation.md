# Configuration generations

Replace a checkout's services when their configuration changes, never take an old process for the new generation, and keep the data.

## Sub-features

A project override (`[override.services.redis]`) changes the locked service version and leaves the bundle pins as they were; after the change, `status` reports the session stale with no service ready, and `exec --require-all` refuses with `service_unavailable` without running the command; an `up` onto another major version fails with `start_failed` (a detail marked `changed`), the old process is gone and the service is still withheld; going back to the old version starts a new session on a new process, with the data kept.

## How to get to it (user POV)

`[override.services.<name>]` in `stack.toml`, `stack compile`, `stack status --json`, `stack up`, `stack exec --require-all -- <command>`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 6-configuration-generation`. It runs after `1-independent-checkouts`, whose git bundle sources (`pybase` and `obs` at `v1`) the checkout `appD` uses.

The two compile results carry the bundle pins and the version's `moved_from`; a Redis key written under version 7 is read back after the recovery.

## Gotchas

The `start_failed` is the refusal to start a service on data created under another major version, so the scenario expects the `up` to fail. CI runs every scenario in file-name order, where `11-field-regressions` and `16-task-deadline` have already created `$W/appD`: there the example app is copied into `appD/app`, the edits change nothing, and the override goes into scenario 16's `stack.toml`. On all three Services platforms of main's CI at 5d35a152 (run 48107111368), both compiles have no bundles, the override's `redis` is the only service, scenario 16's `probe` the only task, and the override replaces nothing (`replaced: []`). So in CI the bundle-pin comparison compares two empty lists, and the override never replaces a service a bundle supplies (here `pybase`'s Redis). The Redis generation checks still run for real there: 7.4.7 to 8.12.1, the stale status, `start_failed` on the other major version's data, and the recovery. A separate change to the e2e scenarios will fix the collision; `drive.sh` runs the scenario on a fresh `appD`, as written.
