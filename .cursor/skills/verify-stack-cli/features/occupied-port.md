# Occupied ports

Refuse to start on a port something else holds, never stop the holder, and recover by moving.

## Sub-features

A foreign listener on an assigned port makes `up` fail with `port_conflict` naming the service, the port, that it is not pinned and a hint to `--reassign-ports`, before any start and without recording a session; `down` then owns nothing and reports the listener as a conflict; `compile --reassign-ports` moves the port, and the checkout starts, verifies and has logs; after a reassign while the services run, an `up` whose new port is taken stops the previous generation first and fails within 15 seconds with `port_conflict`, then starts on that port once it is free; `install` on a copy of the checkout made after its tools are in place reports a compile and an install step, records no session, and leaves `psql` and `redis-server` on PATH in `exec`, and `status` of that copy, never started, succeeds and reports it not started; Redis starts, every check ready, with a bundle that supplies a `redis-cli` shim that would hang on `ping`.

## How to get to it (user POV)

`stack up`, `stack down`, `stack compile --reassign-ports`, `stack logs <service> --tail N`, `stack install`, `stack status --json`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 9-occupied-port`. The scenario makes its own bundle sources (`pybase-9`, `obs-9`) and git configuration; it runs after `1-independent-checkouts` like the others.

The foreign listeners are Python sockets on 127.0.0.1; the scenario checks that each is still alive after the `up` refused on its port, and the first again after the first `down`. A conflict whose `holder` is not the listener's PID is printed as a note, not a failure.

## Gotchas

The shim need never run. `ServiceEnv::preset_path` puts the pinned server directory first. Stack checks TCP readiness and verifies Redis identity over the wire. The fixture shows that a bundle with a hanging `redis-cli ping` shim still starts successfully. It does not count downloads or prove which client ran.
