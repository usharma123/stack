# Occupied ports

Refuse to start on a port something else holds, never stop the holder, and recover by moving.

## Sub-features

A foreign listener on an assigned port makes `up` fail with `port_conflict` naming the service, the port, that it is not pinned and a hint to `--reassign-ports`, before any start and without recording a session; `down` then owns nothing and reports the listener as a conflict; `compile --reassign-ports` moves the port, and the checkout starts, verifies and has logs; after a reassign while the services run, an `up` whose new port is taken stops the previous generation first and fails within 15 seconds with `port_conflict`, then starts on that port once it is free; `install` compiles and installs the locked tools without a session, and `status` of a checkout never started succeeds and reports it not started; Redis whose preset readiness command (`redis-cli ping`) hangs still starts and verifies.

## How to get to it (user POV)

`stack up`, `stack down`, `stack compile --reassign-ports`, `stack logs <service> --tail N`, `stack install`, `stack status --json`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 9-occupied-port`. The scenario makes its own bundle sources (`pybase-9`, `obs-9`) and git configuration; it runs after `1-independent-checkouts` like the others.

The foreign listeners are Python sockets on 127.0.0.1; the scenario checks after each step that they are still alive. A conflict whose `holder` is not the listener's PID is printed as a note, not a failure.

## Gotchas

The hanging-readiness `up` runs in a process group of its own, bounded at 120 seconds (macOS ships no GNU `timeout`), so a regression ends its waiting clients before the harness cleans up.
