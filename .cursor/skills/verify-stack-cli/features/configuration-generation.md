# Configuration generations

Upgrade a running checkout and check that stale endpoints stay unavailable until the new session is ready.

## Sub-features

Scenario 6 records both bundles’ Git commits, changes NATS from 2.10 to 2.11 and checks the unchanged pins and NATS `moved_from`. Installation leaves the old session stale. Every service is withheld, and `exec --require-all` fails with `service_unavailable` before writing its marker.

## How to get to it (user POV)

Run `stack compile`, `stack install`, `stack status --json` and `stack up` after editing the NATS version.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 6-configuration-generation`. In `appGeneration`, the session ID and server PID change. The old process exits, NATS reports 2.11 on `/varz`, the Redis key survives and `down` confirms shutdown.

## Gotchas

Keep curl on PATH. The scenario uses the Git tags created by scenario 1.
