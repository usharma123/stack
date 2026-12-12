# Pilot protocol

Two different things are measured, and their results must never be mixed:

1. **Scripted concurrency** (`eval/harness/pilot.py`): deterministic workers drive stack the way
   an agent task would, several projects at once, with controlled failures. It measures whether
   stack keeps instances separate and cleans up under concurrency. It says nothing about how
   productive agents are.
2. **Real-agent task completion**: independent coding agents do real tasks in their own
   checkouts. The matched Stack-vs-existing-setup benchmark in [`bench/`](../bench/README.md)
   now implements this, and its protocol supersedes the real-agent section below. It has not
   been run with a real agent yet; no productivity claim exists.

## Scripted concurrency pilot

```sh
cargo build --release
python3 eval/harness/pilot.py --stack target/release/stack --projects 3 --rounds 2 \
  --phases fresh,cached --failures service_kill,runner_death
```

- Needs only the Stack binary under test, Python 3.9+, and port 5432 free (or occupied:
  withheld endpoints must never reach it).
- HOME, XDG and Stack's state, data and cache directories are isolated under a short
  `/tmp/spl.*` directory, and inherited Stack overrides are dropped. `fresh` starts with an
  empty store and no downloads; `cached` reuses that HOME, and so its store, with new project
  checkouts. With `--phases cached` alone, the pilot primes the store with `stack install`.
- Each round runs every project concurrently. A worker starts the stack with `--owner-pid` of a
  stand-in runner process, runs the bundled task (`uv sync`, `pytest`, `stack run seed`, the
  bundled `acme` CLI), checks over the app's own `DATABASE_URL`/`REDIS_URL` which Postgres data
  directory and Redis directory it reached, samples verified `exec` latency, then stops.
- The pilot assigns failures deterministically. `service_kill` sends SIGKILL to the project's
  Postgres. The next `exec --require-all` must refuse, then succeed after `up` restores the service.
  Once every worker has finished its task and any recovery, the pilot kills the owners
  marked `runner_death` without calling `down`. A single `stack gc` must reclaim exactly those
  projects while the other owners are alive. The remaining workers then run `down` in parallel.
  Select one failure or pass `--failures ''` for a single project and round.
- Each run writes metadata, per-command events and logs, and a summary under
  `eval/results/pilot-<run id>/`. The pilot exits with a failure if a task, identity probe,
  verified execution, recovery or shutdown fails, or if it finds a wrong instance or a
  surviving process. It retains the workspace if cleanup cannot confirm shutdown.
- After each round the pilot checks recorded service PIDs and scans the isolated run directory
  for processes, even after a failed start. A process that detached with no recorded PID or
  visible connection to the directory can escape observation. Older runs checked fewer
  failure paths.

Commit only reviewed summaries and metadata. Keep full logs, event streams and invalid runs
local. If a harness correction affects the results, explain it when publishing a rerun.

## Real-agent protocol (superseded by [bench/AGENTDX-PROTOCOL.md](../bench/AGENTDX-PROTOCOL.md))

Goal: measure task completion, wrong-instance incidents and orphaned processes when
independent agents, not scripts, use stack concurrently.

- **Arms.** Same tasks, same agent model and budget, two arms: (A) stack via MCP (`stack mcp`)
  and (B) the project's existing setup instructions without stack. Randomize arm order per task.
- **Tasks.** At least 12 tasks across at least 3 repositories that need Postgres and Redis
  (e.g. add a migration and endpoint, fix a failing integration test, add a cache layer). Each
  task has a hidden acceptance test run afterwards by the harness, never by the agent. Agents
  judge their own commands by `data.exit_code`, not `ok` (see
  [reading results](user/agents.md#reading-results)).
- **Concurrency.** 4 agents at once on one machine, each in its own fresh checkout, repeated
  over at least 3 rounds; one round per arm starts from an empty tool cache.
- **Controlled faults.** In a fixed, pre-registered subset of runs: a foreign Postgres on 5432,
  killing a service mid-task, killing the agent runner (expect lease reclamation), deleting a
  checkout while its services run (expect `stack gc` to stop what the checkout's supervisor
  recorded, each process only while its pid and start time still match, and then reclaim the
  checkout; see [DESIGN.md](DESIGN.md#runtime-contract). Recreating the directory does not
  restore ownership: a new directory at the old path is a different project and gets
  `session_conflict`. The orphan count for this fault measures what GC leaves behind), a
  foreign listener on a checkout's
  assigned port (expect `port_conflict` and recovery through `stack compile --reassign-ports`).
- **Isolation.** Every agent runs in the [isolated environment](user/worktrees.md#isolated-runs),
  with `HOME` preserved, its own supervisor and the global receipts taken before and after. A
  run that changed a receipt is invalid: keep it and report it beside the rerun.
- **Recorded per run.** Task outcome (hidden test), wall time, agent tool calls, stack errors by
  code, every connection's reached instance (Postgres `data_directory`, Redis `dir`, logged by
  a wrapper), service processes alive after the agent finished and after `stack gc`, the Stack version and
  the releases `stack.lock` pins, machine metadata.
- **Reported.** Completion rate per arm with confidence intervals, wrong-instance incidents and
  orphan counts (absolute), latency distributions. Nothing is reported as a speedup unless both
  arms ran under identical conditions in the same session.

Until this runs, the only measured claims are those of the scripted pilot and the end-to-end
scenarios.
