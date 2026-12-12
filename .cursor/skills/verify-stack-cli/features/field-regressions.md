# Field regressions

Keep fixed what field use of 0.1.21 found.

## Sub-features

`up` exposes only `id` and `started_at` in `.data.session`. It returns one check per service in a result under 2,200 bytes; a custom service's `API_URL` is its loopback address and answers, and `exec`, `stack run` (whether or not the task lists the service) and MCP `stack_run` all see the same URL; the Postgres process carries the checkout token from the supervisor's state (`STACK_CHECKOUT_TOKEN`), and a `stack exec -- env` does not see it; a checkout keeps its data across `down` and `up`; a checkout recreated at the same path starts empty, with the old data moved aside (`replaced-`) and kept; a process carrying this checkout's token on a service's port that nothing recorded is stopped by `up` (`unrecorded`) instead of being called foreign; a service that waits for one declared after it still starts.

## How to get to it (user POV)

`stack up`, `stack exec --require <service>`, `stack run <task>`, `stack mcp` (`stack_run`), `stack down`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 11-field-regressions`. The checkout `appR` uses the example `pybase` bundle by path; `appT` pins Python 3.13. Both services must become ready within two minutes despite their reverse dependency order.

## Gotchas

The token check reads the Postgres process's environment with `ps eww`. The recreated checkout is a copy made while the old directory (`appR-old`) is kept, so the new directory cannot reuse its inode. The stray process is started directly, not through `stack exec`, whose command mark would exempt it.
