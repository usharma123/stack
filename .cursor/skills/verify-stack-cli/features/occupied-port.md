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

The shim's `ping` is not shown to run: Redis's readiness is a port check (`preset_ready` in `src/supervisor.rs`) and its identity is asked over the wire (`src/wire.rs`, the real `redis-cli` only as a fallback), so the scenario establishes only that such a bundle does not stop Redis from starting. Which `redis-cli` the service finds first is not checked either: Stack puts the pinned Redis's directory first on the service's PATH (`supervisor::pinned_path`, called from `src/session.rs`). By then the tools are installed, so `install` installs nothing (CI's result says every pinned release is already installed). The `up` with the shim runs in a process group of its own, bounded at 120 seconds (macOS ships no GNU `timeout`). If it runs out, the scenario kills that process group and waits for its leader, the `stack up` process. A probe Stack starts in a process group of its own (`spawn_piped` in `src/process.rs`) is outside that group, and the scenario does not assert that it is gone.
