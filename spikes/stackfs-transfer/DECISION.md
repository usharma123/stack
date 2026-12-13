# Keep StackFS experimental

**Decision for [#66](https://github.com/usharma123/stack/issues/66), 2026-12-12.**
Keep the thin-pack prototype and the existing local snapshot implementation. Do not add
`stack remote` to the release. The worker reused a real seeded database correctly, and
thin packs cut median SSH bytes by **64–83%** against warm rsync on the edited fixtures.
Warm rsync finished sooner in **all 21 paired edited runs** on loopback. The small transfer
buys no demonstrated test-turnaround advantage here.

## What worked

The [snapshot identity](../../src/snapshot.rs) already combines the canonical Git common
directory with the project subdirectory. The [session startup path](../../src/session.rs)
restores only absent data directories. No product change was needed. We tested the
combination that matters here, a bare mirror with detached, linked checkouts running
two different dirty trees at once.

* A worker-side `stack up` ran a non-idempotent SQL init task. `stack snapshot save seeded`
  saved 40,550,363 logical bytes. The seed checkout was purged and removed. A separate Git
  repository using the same Stack state listed **zero** snapshots.
* Both new checkouts ran `stack compile --locked` and `stack up --from-snapshot seeded`.
  Both reported Git project `3c51ccb0ee878d84` and verified PostgreSQL 17.12 instances,
  used full copies in different data directories and ran **no** init tasks. The live
  servers used ports 28722 and 26689.
* `stack run test` checked the unstaged edit over a staged edit, an opted-in new file,
  a deletion and the seed row, then wrote a checkout-specific row. A second `up` skipped
  restoring over each existing database. B saw only `b, seed`. A still saw only `a, seed`
  after B shut down. These are correctness checks, not a database speed benchmark.
* The worker ran `down --purge`, checked that only the base objects and refs remained,
  removed the saved snapshot and mirrors and stopped SSH. There were no TCP listeners
  left. Docker removed the container. No checkout or database came from the host.

## Transfer results

Each cell is the median of **seven measured runs after one warm-up** for that method and
scenario. All 224 transfers, warm-ups included, matched an independent expectation for the
file names, bytes and executable bits. The one-time base seed used 8,388,018 application
bytes and 8,402,472 bytes reported by SSH, including the reply. Its 879 ms also built the
rsync reference. The following comparisons exclude that seed.

**OpenSSH bytes sent plus received**, with a fresh connection for every operation.
These are client-reported session counters. They exclude network-layer overhead such as
TCP/IP headers. The application-only totals below show why that distinction matters.

| Method | Clean | Small | Large files | Many files |
|---|---:|---:|---:|---:|
| Thin Git pack | 7,000 | 9,392 | 8,928 | 33,600 |
| Non-thin Git delta | 7,000 | 54,468 | 1,255,560 | 380,276 |
| Full Git pack | 8,402,472 | 8,404,612 | 8,404,064 | 8,427,248 |
| Cold rsync `-a` | 14,463,536 | 14,452,296 | 14,465,200 | 14,431,260 |
| Cold rsync `-az` | 7,682,948 | 7,678,548 | 7,685,212 | 7,668,176 |
| Warm rsync `-az --link-dest` | 17,876 | 26,132 | 52,396 | 111,800 |
| tar + gzip | 8,335,940 | 8,329,852 | 8,337,024 | 8,317,916 |

**Application bytes sent plus received** count Git headers, packs and replies, the
compressed tar stream, or rsync's `--stats` counters. The tar and rsync verification
digest travels in the SSH command, outside their application counters. The Git digest
travels in the application header.

| Method | Clean | Small | Large files | Many files |
|---|---:|---:|---:|---:|
| Thin Git pack | 304 | 2,700 | 2,232 | 26,904 |
| Non-thin Git delta | 307 | 47,752 | 1,247,707 | 373,245 |
| Full Git pack | 8,388,018 | 8,390,179 | 8,389,610 | 8,412,717 |
| Cold rsync `-a` | 14,435,616 | 14,424,310 | 14,437,120 | 14,402,466 |
| Cold rsync `-az` | 7,669,023 | 7,664,628 | 7,671,297 | 7,654,315 |
| Warm rsync `-az --link-dest` | 10,642 | 18,897 | 45,162 | 104,504 |
| tar + gzip | 8,316,084 | 8,309,641 | 8,316,989 | 8,297,223 |

**Elapsed milliseconds** cover packing or compression, SSH startup, transfer, materialization,
file verification and cleanup. Git also checks the object graph and creates a detached worktree.
The other methods produce plain files. The harness buffers packs and tar before connecting.
All methods use the same private capture, timed once per round and shown separately. These
timings exclude database work, test execution and fixture generation.

| Method | Clean | Small | Large files | Many files |
|---|---:|---:|---:|---:|
| Thin Git pack | 413 | 420 | 522 | 461 |
| Non-thin Git delta | 418 | 415 | 572 | 488 |
| Full Git pack | 727 | 635 | 781 | 796 |
| Cold rsync `-a` | 516 | 468 | 462 | 477 |
| Cold rsync `-az` | 511 | 467 | 523 | 469 |
| Warm rsync `-az --link-dest` | 443 | 351 | 392 | 430 |
| tar + gzip | 1,104 | 935 | 1,114 | 1,073 |
| Shared capture | 162 | 144 | 156 | 169 |

These wall times describe one shared machine. During the matrix the Linux VM's one-minute
load averages at the endpoints were 13.4 and 5.1 on 18 visible CPUs. The container was
limited to two CPUs and 2 GiB. For example, individual large-file rounds took 391–663 ms
for thin packs and 301–467 ms for warm rsync. There was no WAN, cross-machine latency or
bandwidth cap. The measured differences cannot predict a hosted worker's performance.

## Method and evidence

[Run instructions](README.md) · [raw samples](results.json) · [table generator](report.py)

* Stack 0.2.0 from `6b07f510`, built with Rust 1.93.1 in debug mode without debug symbols.
  Linux arm64 in Docker Desktop, Git 2.39.5, OpenSSH 9.2p1, rsync 3.5.0, Python 3.11.2.
  The recorded JSON includes the exact binary SHA-256 and tool strings.
* The [generator](bench.py) uses seed 66 and a single root of 869 files of mostly
  pseudo-random hexadecimal text. This retains the archived experiment's seven methods
  and four edit shapes while using wholly synthetic content. The old repository results
  are not comparable. Each round shuffles the order of the seven methods. Every delta
  starts against the same base. Full packs start in an empty mirror. Warm rsync must reuse
  a reference inode. Every method must exit successfully, including the SSH receiver.
* Clean has no eligible edits. Small inserts 20 lines in three files, adds a working edit
  on top of staging, opts in a 2 KiB file, deletes one and ignores 5 MiB. Large inserts
  ten lines in each of four large files. Many edits 40 files, adds ten, deletes five and
  changes two executable bits. Every scenario includes denied and unselected files.
* In `results.json`, `trees` records base, tree and file count. `captures` records scenario,
  round and milliseconds. `samples` records scenario, round, method, application TX/RX,
  SSH TX/RX and milliseconds. `seed` omits scenario and round. Round zero is warm-up.
  `postgres` records the three checkouts separately. Formatting differs from the emitted
  JSON only in whitespace.

## What would change the decision

A product proposal would need a bounded capture contract for real histories and Git
settings, a way to handle secrets beyond filenames, and recovery after lost connections.
It would also need an end-to-end time-to-test comparison against a warm setup script under
representative latency. This local run cannot answer those questions. The experiment adds
no filesystem layer, lazy loading, incremental sync, editing, handback or infrastructure.
