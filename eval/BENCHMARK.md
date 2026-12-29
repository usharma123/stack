# Runtime benchmarks

Use the worktree benchmark for batches of agent calls and the direct host benchmark for
a single command with installed tools or running services. The [agent benchmark](../bench/README.md)
measures task completion separately.

## Concurrent worktrees

Run this offline with Git, Python 3.9+ and two Stack binaries that read the same lock format.

```sh
python3 eval/harness/paired_worktrees.py \
  --baseline /path/to/baseline/stack --candidate target/release/stack \
  --worktrees 120 --jobs 8 --pairs 80 --out eval/results/worktrees-NEW-RUN
```

The baseline compiles each linked worktree in an isolated home. All worktrees share one
registry. Each reserves ports for three services that stay stopped. The first eight worktrees
receive simultaneous calls. For each batch the harness measures elapsed time until every
response arrives. CLI batches launch separate processes. MCP batches send one request per
worktree to a persistent server for each binary. Request encoding and result validation
happen outside the MCP timer.

The harness alternates which binary goes first and discards four warmup pairs per command.
It checks the ports returned by `compile --locked` and `inspect`, the working directory printed
by `exec` and `run`, both forms of each MCP response, and every final reservation. A failed
check aborts the run. A successful run writes `results.json` with the inputs, binary and
source hashes, raw batch times, and nearest-rank p50 and p95. Report these as batch times.
They exclude installation and service startup.

## Direct host command entry

Historical results comparing the released 0.1.4 with a candidate on the previous runtime
are in [PERFORMANCE.md](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/PERFORMANCE.md) and [evidence](https://github.com/usharma123/stack/tree/v0.3.1/eval/archive/evidence), at the v0.3.1 tag.

`harness/paired-host.py` compares two Stack binaries, a baseline and a candidate, both 0.2.0
or later. It launches both directly on the same host, without Docker transport. Run it once
the candidate is built and other performance work has stopped. Both benchmarks use the same host lock. Other builds and tests can still interfere.

```sh
python3 eval/harness/paired-host.py \
  --baseline <released stack binary> \
  --baseline-build-info <release>/build-info.json \
  --candidate target/release/stack \
  --pairs 50 --warmup 5 --order alternating \
  --out eval/results/paired-host-NEW-RUN
```

`--baseline-build-info` is optional. When given, the baseline must be that release's artifact
for this host (`darwin-arm64`, `darwin-x64`, `linux-arm64` or `linux-x64`), by SHA-256. This
checks artifact identity, not independent publisher attestation. Use
`--order random --seed 20261005` for reproducible randomized pair order. `--cases tool-only`
selects a short service-free smoke run.

Each variant and case gets a disposable project, HOME, and Stack state, cache and tool store.
The tool-only fixture requests uv 0.12.23. The verified fixture adds the `postgres` (17) and
`redis` (8) presets, which Stack runs from its published builds (PostgreSQL 17.12 and Valkey
8.1.12, from `usharma123/stack-binaries`). Setup compiles, runs `stack install`, primes
`exec -- true` and, for the verified case, starts the services before sampling. This can take
minutes on a fresh isolated HOME and needs network access.

The executables each case needs are resolved through `stack exec` (`command -v`), as the
measured command sees them: uv for tool-only; uv, postgres, psql, redis-server and redis-cli
for verified. A missing or invalid one invalidates setup, even if both variants lack it. Both
variants install the same verified artifacts into their own stores, so each executable must
have the same SHA-256 in both; a difference invalidates setup.

The measured commands are `stack exec -- true` and `stack exec --require-all -- true` against
live services. Timing uses `perf_counter_ns` immediately before host process launch until child
exit. It includes process creation, Stack verification and `true`; setup, service identity
probes and receipt writes are excluded. Warmups run in pairs and remain in raw receipts, but do
not enter reported distributions. Alternating order swaps the first variant on every pair. Each
randomized pair chooses its order using the recorded seed.

Before and after verified sampling, the application URLs must reach the PostgreSQL and Redis
data directories recorded in that variant's `.stack/session.json`. The variants have separate
service processes and data. Cleanup runs `stack down` in each isolated project and checks its
confirmation; that stops the project's services and its supervisor. Exceptions, timeouts,
SIGINT and SIGTERM pass through cleanup. A command timeout kills its process group, then bounds
output draining and process reaping so a detached descendant holding a pipe cannot delay cleanup
indefinitely. A cleanup failure invalidates the run and retains its temporary state for
diagnosis. Do not stop any global service to repair a benchmark.

The new output directory contains metadata, binary hashes, the resolved executables' paths and
hashes, fixture files and lock hashes, full stdout/stderr, append-only events with exit outcomes
and nanosecond timings, and a summary. Existing output directories are refused. p50/p95 use
nearest-rank percentiles of successful measured samples. Failures are counted separately. Paired
deltas include only pairs where both commands succeeded and use candidate minus baseline
milliseconds. Any setup, identity, warmup, sample or cleanup failure invalidates the run. A
single warmed host run gives descriptive latency evidence, not an agent-productivity or
universal performance claim.

Run the offline checks without installing tools or starting services:

```sh
python3 -m unittest discover -s eval/harness -p 'test_*.py' -v
python3 -m compileall -q eval/harness
```

`STACK_TIMINGS=1` prints Stack's phase timings to stderr, for example
`STACK_TIMINGS=1 stack exec --require-all -- true`. JSON stdout remains separate. Leave timings
disabled for comparative wall-clock measurements.

# Comparison runners

`current-benchmark.py`, `compose-benchmark.py`, `pixi-benchmark.py` and the shell runners
compare a Stack release with other environment tools. They require prepared `ev-*` ARM64 Linux
images (`images/`) and a downloaded release; Stack runs in `ev-base` and needs nothing else.
`current-benchmark.py` measures Docker exec transport as part of command entry. Setup steps
differ between tools and must not be ranked. Nix covers a toolchain shell, Compose covers
private service networks without the Python fixture, and Pixi uses explicitly scripted manual
service lifecycle. No comparison of Stack 0.2.0 has been run with them.

`release-native.py`, `release-contract.py` and `release-e2e.py` check a published release
against this checkout: the scripted pilot and lock checks, the CLI failure contracts, and the
end-to-end scenarios in a container. Use a new results directory for each run.

The comparisons recorded on Stack 0.1.x are kept unedited under `eval/archive/` at the v0.3.1 tag: the competitor stress test in
[`REPORT.md`](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/REPORT.md), the October 5 comparison in
[`legacy-eval-20261005/`](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/legacy-eval-20261005/README.md), with
[`evidence/released-0.1.4-context.json`](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/evidence/released-0.1.4-context.json)
as a small extract, and the retired benchmark in
[`competitor-20261006/`](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/competitor-20261006/README.md).
At that tag, `eval/archive/legacy-eval-20261005/harness/verify-comparison.py` checks saved historical claims
read-only. Raw receipts and binaries remain under ignored `eval/results/`; do not commit that
directory or downloaded binaries.
