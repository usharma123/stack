# Deleted checkouts

Clean up after a checkout whose directory is gone: stop its services, release its ports, and keep its data until asked to remove it.

## Sub-features

`gc` reports the deleted checkout (`project directory deleted`) as stopped, with a port released and the data kept (and where); the recorded processes are dead, the port registry holds no reservation for it, and the directory is not recreated; `gc --reclaim-data` removes the kept data; a further `gc` finds nothing to do.

## How to get to it (user POV)

`stack up`, delete the checkout, `stack -C <existing-parent> gc --json`, `stack gc --reclaim-data`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 7-deleted-project`. It runs after `1-independent-checkouts`, whose git bundle sources the checkout `appE` uses.

The session file names Stack's own supervisor and its state directory before the checkout is deleted; the kept Postgres data is found by its `PG_VERSION` at the path `gc` reports.

## Gotchas

`gc` looks at every checkout in the fixture's Stack state, not only `appE`. Under `drive.sh` the only others are scenario 1's, which still exist; the scenario checks what `gc` did to `appE` and does not recheck theirs.
