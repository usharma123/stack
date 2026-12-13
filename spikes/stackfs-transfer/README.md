# StackFS transfer experiment

[Issue #66](https://github.com/usharma123/stack/issues/66) asks whether a Linux worker can
run tests on a dirty Git checkout and reuse a Postgres snapshot. The experiment runs
**generated fixtures only**. See the [decision and measurements](DECISION.md).

The starting point was the archived transfer prototype at
[74f2e777](https://github.com/usharma123/stack/tree/74f2e77740c6fb5c5ecf3db0d9939ece0bd8020d/spikes/stackfs-transfer).
This version keeps its synthetic commit, thin pack, quarantined receiver and seven comparison
methods. It replaces the source-side Git emulation and macOS worker stand-in. It accepts no
repository, host, remote shell, private key, command, tap or meter path.

## Run locally

From the Stack repository root, with Python 3.11+ and Git on macOS or Linux, run the
zero-transport example and fixture tests. Leave out the include flag to see the new note
excluded. A dry run shows names, object IDs and reasons, never file contents.

~~~sh
lab=spikes/stackfs-transfer
python3 -B "$lab/capture.py" --dry-run --include 'new/*'
python3 -B -m unittest discover -s "$lab" -v
~~~

The Linux run also needs Bash, Rust 1.93.1 with the locked dependencies already cached,
and a running local Docker engine on a Unix socket with the arm64 or amd64
`rust:1.93.1-bookworm` image already available. The driver never starts Docker or pulls images.
The first command below downloads signed-index Debian packages for OpenSSH, rsync and
their libraries, plus the public PostgreSQL 17.12 release checked against the repository's
[recorded checksums](../../tests/fixtures/runtime/stack-binaries/postgres-17.12).
This happens in a separate, disposable container without mounts, fixture data or source.
The remaining commands run offline.

~~~sh
"$lab/linux.sh" prepare
"$lab/linux.sh" smoke > target/stackfs66/smoke.json
"$lab/linux.sh" benchmark > target/stackfs66/benchmark.json
python3 -B "$lab/report.py" < target/stackfs66/benchmark.json
~~~

Smoke runs all four scenarios once per method, plus deliberately wrong digests for Git, tar
and warm rsync. Benchmark runs eight rounds per scenario. Both run the Python tests and the
live Postgres check. Progress goes to stderr. Use results only on exit zero. A shortened
matrix is rejected by the report script. Use `python3 -B "$lab/report.py" < "$lab/results.json"`
to check the recorded run without Docker.

## Boundaries

* An offline builder sees only the Rust compiler inputs, vendored dependencies and its
  worktree-local output directory. The experimental code never enters the binary.
* A separate Linux container runs with `--network=none`, no host mounts or published ports,
  two CPUs, 2 GiB RAM and a 20-minute worker timeout. It gets only an explicit list of
  harness files, the binary and public dependencies. The harness checks that only loopback
  is up. Source and receiver have distinct non-root accounts and private directories.
* Each job generates fresh Ed25519 host and client keys inside this container. SSH pins the
  host key, uses no agent or user configuration and connects only to `127.0.0.1:2222`. A
  forced command handles the experiment. The package scripts never run. No system SSH
  service, config or known-hosts file is used or changed.
* The worker installs real Postgres from its own loopback HTTP fixture using the existing
  debug-only `STACK_TEST_ARTIFACT_ORIGIN` and a generated version 4 lock. Only the worker
  creates a database. The laptop supplies no database directory.
* Each container is named uniquely and auto-removed. On failure the driver targets only
  the ID in its private job directory. On success the worker verifies the mirror contents,
  removes the snapshot and mirrors, and checks that no TCP listener remains. Build caches,
  downloads and redirected reports stay under `target/`. No Docker prune or host cleanup
  is needed.

## What is captured

1. Generate a SHA-1 repository with a single synthetic root commit. After fixture setup,
   all capture Git commands run in a **separate directory** with separate objects and index,
   a minimal environment, no hooks or filters and no source alternates. Copy the packed
   base and index, skipping loose staged objects. Validate the known HEAD, config and layout.
   This avoids freshening the source's pack timestamps and running a source clean filter.
2. Read tracked regular files from disk, including staged additions and later edits. A
   missing file is deleted. A staged removal that still exists on disk is untracked.
   Reject symlinks, hard links, special files, case or normalization collisions, unmerged
   entries, skip-worktree/assume-unchanged bits, submodules, attributes, untracked ignore
   rules and unexpected Git metadata or configuration. Unsupported repositories are out
   of scope, including linked source worktrees, partial clones and split indexes.
3. Apply case-folded, NFC-normalized deny patterns to every component, including tracked
   paths. `.env*`, `.stack`, `.ssh` and common key names always win. A denied base path
   rejects the seed. Only unignored files matching an explicit include pattern are added
   from the untracked set. Include patterns use Python `fnmatchcase` over the full relative
   path, so `*` crosses slashes. File reads use directory descriptors, no-follow opens and
   before/after stat checks.
4. Rebuild the private index with Git and check the written tree against the selected names.
   A deterministic commit has the base as its sole parent. An unchanged tree reuses the
   base and needs no delta.
5. One SSH connection carries a bounded JSON header and at most 32 MiB of pack data per
   Git operation. The receiver checks the seed, uses `index-pack --strict` with `--fix-thin`
   for deltas, and validates the graph, parent, tree and packed object set in quarantine.
   It temporarily links in the pack and checks out the exact commit detached. The returned
   view must match every expected filename, executable bit and SHA-256 file digest. Each
   delta is removed after its run. The next round starts with only the pinned base.

These constraints are specific to a trusted, stable fixture with a single writer. Capture
is linear in the base and selected bytes and is not atomic. A copied secret under an
allowed name evades path filtering. The fixture's single root deliberately avoids exposing
prior history. A general Git mirror includes that history. The receiver can execute the
fixture's code, so this boundary is unsuitable for untrusted tenants. Loss of a session
can lose its result. There is no durable recovery protocol.

## Release boundary

The root [Cargo manifest](../../Cargo.toml) excludes `spikes/`. The
[npm package](../../npm/package.json) uses a file allow-list under `npm/`.
`publish = false` alone would still allow files in a local Cargo archive. There is no
shipping command, dependency, release version change or CI requirement for this experiment.

~~~sh
python3 -B "$lab/packages.py"
~~~

This builds a local Cargo archive offline and runs the real npm assembler in a temporary
directory with synthetic binaries for all four platforms and an exclusion canary inside
the staged package root. It inspects both tarballs, including required files. It never
publishes. The check needs Node.js 22.14+ and npm in addition to the cached Cargo inputs.
