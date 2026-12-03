# StackFS transfer spike — recorded benchmark

Recorded with `python3 bench.py --iterations 7 --warmup 1 --json results.json` (raw samples, sanitised
commands and per-iteration verification are in `results.json`).

## Provenance

- The full benchmark below was measured at commit **`ba354ab`**. It was **not** re-run after review round 1,
  on purpose: the machine was shared and heavily loaded, and the wire bytes are the result that matters. A
  full re-run I had started after the fixes was stopped partway through scenario Z, before it wrote any
  results.
- Changes since `ba354ab` that touch the capture or transfer path (commit `f0fd748`):
  - capture now hashes blobs in Python (`git hash-object --path --stdin` only for files with conversion
    attributes; the fixture has none) and builds the synthetic commit in Python;
  - the source-side git environment is an allow-list;
  - the worker receives into a quarantine with `index-pack --strict`, checks containment, and verifies the
    checkout (`git status` plus a file count) after `worktree add`.
- For the incremental arms the spot check below measured the **same sizes** (client→worker bytes and pack
  bytes) as the recorded run. Equal sizes are what was compared; the pack bytes themselves were not diffed.
- The full-pack arm (`git-full-pack`, and the `seed-base` cost) is **not** reproducible byte for byte
  across benchmark runs: a reviewer measured 8,620,003 B where 8,610,420 B was recorded (~10 KB, 0.1%).
  Explanation, from a probe run after round 2 (three independent fetches of the same `origin/main` into
  fresh throwaway repos): the fixture's fetched pack differed on every fetch (8,545,769 / 8,588,575 /
  8,565,035 B, 6358 objects each). `upload-pack` builds that pack afresh per fetch and its delta choices
  are not stable. The full-pack arm repacks the fixture's history, so its size follows the fixture's pack;
  repacking a given fixture is deterministic (default threads and `pack.threads=1` gave identical sizes
  for each of the three). `bench.py` fetches the fixture once per run, so the 7 samples within a run
  match while separate runs differ by thousands of bytes. The incremental thin/non-thin packs contain only
  objects that are new relative to the base, so they did not move.
- **Host load:** the original run did not record load. A reviewer spot-checking during the same period saw
  a load average of about 19 on 18 cores. `bench.py` now records `uptime` and the load average at start and
  end (`machine.load_at_start` / `load_at_end` in its JSON). Wall-clock numbers below are therefore **not
  rankable**.

### Spot check at `f0fd748`

`fleet-run python3 bench.py --iterations 1 --warmup 0 --scenarios S,L --arms stackfs-thin,stackfs-nonthin`
(output kept out of `results.json`). Load average at start: 9.69 / 23.14 / 24.45 (1/5/15 min); at end:
8.73 / 22.49 / 24.21. All four runs passed tree verification.

| scenario | arm | tx bytes @ba354ab → @f0fd748 | rx bytes | pack bytes |
|---|---|---:|---:|---:|
| S | stackfs-thin | 1,837 → **1,837** | 565 → 561 | 1,592 → **1,592** |
| S | stackfs-nonthin | 44,791 → **44,791** | 569 → 568 | 44,546 → **44,546** |
| L | stackfs-thin | 15,595 → **15,595** | 566 → 564 | 15,350 → **15,350** |
| L | stackfs-nonthin | 598,325 → **598,325** | 570 → 567 | 598,044 → **598,044** |

- Client→worker bytes and pack bytes are the same sizes as recorded.
- Worker→client differs by 1–4 bytes. The JSON ack carries timing fields and worker-side paths, whose
  lengths vary from run to run (temp dir names, decimal widths).
- In this spot check the worker's `worktree add` phase took 365–594 ms, versus 138–288 ms in the recorded
  medians below. This is consistent with the new post-checkout check, but on a loaded host one sample is
  not a measurement.

## Environment

| | |
|---|---|
| machine | Apple M5 Pro (`Mac17,13`), 18 cores, arm64 |
| OS | macOS 27.2.1 (APFS) — worker and client on the same box |
| git | 2.56.1 |
| rsync | Homebrew rsync 3.5.2, protocol 33 (`/opt/homebrew/bin/rsync`, first on `PATH`; `--link-dest` probed with a real hardlink check: supported). `/usr/bin/rsync` is openrsync (protocol 29) and was **not** used. |
| tar | bsdtar 3.5.3 (libarchive 3.7.4, zlib 1.2.12) |
| python | 3.12.16 |
| date | 2026-12-03 |
| fixture | throwaway clone (read-only fetch) of this repo's `origin/main` = `27de0f94536a80de3a3d56bf1b62401ce4c81b9f`, 869 tracked files, full history (751 commits) |
| git config | `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1` for fixture, client and worker |

## Scenarios (seeded, deterministic; seed `20261203`)

All arms use `--include bench_new/** --include .env`; `.env` is denied anyway (deny wins).

- **Z** — no edits.
- **S** — 20 inserted lines across `src/snapshot.rs`, `src/discover.rs`, `src/doctor.rs`; opted-in
  untracked `bench_new/notes.txt` (2 KiB); delete `docs/pilot-protocol.md`; 5 MiB gitignored
  `target/big.bin`; untracked denied `.env`.
- **M** — 10 inserted lines each in `Cargo.lock`, `bench/run.py`, `src/session.rs`, `src/process.rs`.
- **L** — 40 modified files under `src/` + `tests/` (2–7 lines each), 10 new opted-in files
  (`bench_new/file*.rs`, 1–4 KiB), 5 deletes (`tests/oci_auth.rs`, `src/setup.rs`,
  `tests/platform_variants.rs`, `src/provider/mise.rs`, `tests/e2e/native.sh`), `chmod +x`
  `tests/e2e/ci-oci.sh`, `src/timing.rs`.

## Arms (every wire metered by `transport.py`; exact commands in `results.json`)

| arm | what runs |
|---|---|
| stackfs-thin | `stackfs_spike.py sync` → warm mirror (seeded once; the worker root is restored to the seeded state before every iteration, untimed). `pack-objects --thin --revs --delta-base-offset` `<commit> ^<base>` |
| stackfs-nonthin | same, without `--thin` |
| rsync-cold -a / -az | `rsync -a[z] --from0 --files-from=LIST -e "python3 transport.py --meter M --rsh" --rsync-path=/opt/homebrew/bin/rsync SRC/ localhost:EMPTY/` |
| rsync-warm link-dest -az | same with `-az --link-dest=BASE` into a fresh dir per run; `BASE` is an `rsync -a` copy of the clean logical file set made before the edits (mtimes preserved, so unchanged files are hardlinked, changed files are delta-transferred against the BASE copy) |
| tar-gz | `tar -czf - -C SRC --null -T LIST \| python3 transport.py --meter M -- tar -xzf - -C EMPTY` |
| git-full-pack | `stackfs_spike.py sync --allow-full-pack` into an empty worker root: full non-thin pack of everything reachable from the synthetic commit (incl. history) → `index-pack` into an empty bare repo → `worktree add` |

**One-time `seed-base` cost** (full pack of `origin/main` history into an empty mirror; median of 7, warm-up
discarded): **tx 8.2 MiB (8,610,170 B), rx 294 B, pack 8,609,538 B, wall 412 ms (403–857)**.

## Fidelity verification

Every iteration of every arm (224 runs incl. warm-ups) had its materialised tree compared with the expected
logical file set (`viewlib.expected_view`: index + disk, no `.git`, no gitignored, no non-opted untracked,
no denied paths) by `{relpath: (kind, exec bit, sha256 | symlink target)}`. **All 224 matched**, so the
arms moved the same file set and the comparison is valid. `files` below is the count materialised.

## Results (median of 7; min–max shown where samples differ)

| scenario | arm | verified | tx | rx | total | files | wall ms median (min–max) |
|---|---|---|---:|---:|---:|---:|---:|
| Z | stackfs-thin | yes | 238 B | 499 B (498 B–499 B) | 737 B (736 B–737 B) | 869 | 1268 (759–2146) |
| Z | stackfs-nonthin | yes | 238 B | 502 B (501 B–502 B) | 740 B (739 B–740 B) | 869 | 724 (562–1137) |
| Z | rsync-cold -a | yes | 14.5 MiB | 16.8 KiB | 14.5 MiB | 869 | 1604 (1366–5764) |
| Z | rsync-cold -az | yes | 6.6 MiB | 16.8 KiB | 6.6 MiB | 869 | 1169 (1034–2063) |
| Z | rsync-warm link-dest -az | yes | 26.1 KiB | 100 B | 26.2 KiB | 869 | 3112 (1807–12249) |
| Z | tar-gz | yes | 6.7 MiB | 0 B | 6.7 MiB | 869 | 1268 (1020–1705) |
| Z | git-full-pack | yes | 8.2 MiB | 569 B (566 B–569 B) | 8.2 MiB (8.2 MiB–8.2 MiB) | 869 | 719 (683–781) |
| S | stackfs-thin | yes | 1.8 KiB | 565 B (564 B–566 B) | 2.3 KiB (2.3 KiB–2.3 KiB) | 869 | 751 (696–1474) |
| S | stackfs-nonthin | yes | 43.7 KiB (43.7 KiB–43.7 KiB) | 569 B (568 B–570 B) | 44.3 KiB (44.3 KiB–44.3 KiB) | 869 | 1326 (742–2572) |
| S | rsync-cold -a | yes | 14.5 MiB | 16.8 KiB | 14.5 MiB | 869 | 4984 (1197–9532) |
| S | rsync-cold -az | yes | 6.6 MiB | 16.8 KiB | 6.6 MiB | 869 | 2688 (1304–6950) |
| S | rsync-warm link-dest -az | yes | 32.0 KiB | 1.5 KiB | 33.5 KiB | 869 | 2366 (1866–15061) |
| S | tar-gz | yes | 6.7 MiB | 0 B | 6.7 MiB | 869 | 2569 (1380–7622) |
| S | git-full-pack | yes | 8.2 MiB | 569 B (567 B–569 B) | 8.2 MiB (8.2 MiB–8.2 MiB) | 869 | 773 (755–1445) |
| M | stackfs-thin | yes | 1.8 KiB | 565 B (562 B–565 B) | 2.3 KiB (2.3 KiB–2.3 KiB) | 869 | 801 (741–1012) |
| M | stackfs-nonthin | yes | 223.4 KiB | 570 B | 224.0 KiB | 869 | 830 (616–1097) |
| M | rsync-cold -a | yes | 14.5 MiB | 16.8 KiB | 14.5 MiB | 869 | 1397 (987–1727) |
| M | rsync-cold -az | yes | 6.6 MiB | 16.8 KiB | 6.6 MiB | 869 | 1028 (986–3760) |
| M | rsync-warm link-dest -az | yes | 38.3 KiB | 8.0 KiB | 46.3 KiB | 869 | 1666 (1419–2312) |
| M | tar-gz | yes | 6.7 MiB | 0 B | 6.7 MiB | 869 | 1171 (933–1300) |
| M | git-full-pack | yes | 8.1 MiB | 569 B (567 B–569 B) | 8.1 MiB (8.1 MiB–8.1 MiB) | 869 | 727 (705–795) |
| L | stackfs-thin | yes | 15.2 KiB | 566 B (564 B–567 B) | 15.8 KiB (15.8 KiB–15.8 KiB) | 874 | 872 (719–1095) |
| L | stackfs-nonthin | yes | 584.3 KiB | 570 B (569 B–571 B) | 584.9 KiB (584.9 KiB–584.9 KiB) | 874 | 1217 (781–1877) |
| L | rsync-cold -a | yes | 14.4 MiB | 16.9 KiB | 14.4 MiB | 874 | 1167 (1049–4527) |
| L | rsync-cold -az | yes | 6.5 MiB | 16.9 KiB | 6.6 MiB | 874 | 1153 (991–1550) |
| L | rsync-warm link-dest -az | yes | 76.0 KiB | 20.7 KiB | 96.6 KiB | 874 | 2061 (1695–2894) |
| L | tar-gz | yes | 6.7 MiB | 0 B | 6.7 MiB | 874 | 1275 (1061–2523) |
| L | git-full-pack | yes | 8.1 MiB (8.1 MiB–8.1 MiB) | 569 B (568 B–569 B) | 8.1 MiB (8.1 MiB–8.1 MiB) | 874 | 904 (884–2139) |

stackfs phase breakdown (medians, ms; pack+tx overlaps index-pack because the pack is streamed):

| scenario | arm | capture | handshake | pack+tx | index-pack (worker) | verify (worker) | worktree add (worker) | pack bytes |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| Z | stackfs-thin | 568 | 212 | 0 | 0 | 64 | 258 | 0 B |
| Z | stackfs-nonthin | 252 | 118 | 0 | 0 | 41 | 177 | 0 B |
| Z | git-full-pack | 193 | 156 | 87 | 132 | 32 | 123 | 8.2 MiB |
| S | stackfs-thin | 314 | 112 | 20 | 27 | 53 | 176 | 1.6 KiB |
| S | stackfs-nonthin | 600 | 196 | 31 | 37 | 81 | 288 | 43.5 KiB |
| S | git-full-pack | 277 | 147 | 86 | 130 | 42 | 112 | 8.2 MiB |
| M | stackfs-thin | 346 | 124 | 25 | 43 | 60 | 141 | 1.5 KiB |
| M | stackfs-nonthin | 372 | 129 | 40 | 44 | 53 | 154 | 223.2 KiB |
| M | git-full-pack | 243 | 133 | 94 | 132 | 40 | 113 | 8.1 MiB |
| L | stackfs-thin | 432 | 107 | 34 | 69 | 45 | 138 | 15.0 KiB |
| L | stackfs-nonthin | 463 | 162 | 131 | 135 | 68 | 202 | 584.0 KiB |
| L | git-full-pack | 343 | 147 | 128 | 169 | 44 | 138 | 8.1 MiB |

## Observations

- **Bytes are stable within a run** (ranges of 1–3 B come from the JSON ack's timing fields; the full-pack
  arm differs between runs, see Provenance). For the incremental
  cases stackfs-thin sends **1.6 KiB (S), 1.5 KiB (M), 15.0 KiB (L)** of pack — 2.3 / 2.3 / 15.8 KiB on the
  wire including handshake, framing and the JSON ack — versus 33.5 / 46.3 / 96.6 KiB for the strongest rsync
  baseline (warm `--link-dest -az`, which needs a pre-seeded base checkout with matching mtimes) and
  6.6–14.5 MiB for cold rsync/tar.
- **`--thin` matters**: non-thin packs are 28× (S), 148× (M, Cargo.lock), 39× (L) larger. A non-thin pack
  still deltas objects against other objects *inside the same pack*, but it must be self-contained, so a
  changed blob whose only good delta base is the old version (already on the worker, not in the pack) is
  sent whole. A thin pack may use objects the receiver already has as delta bases; `index-pack
  --fix-thin` appends those bases on the worker.
- **Z (clean)**: 737 B total, no pack (`commit == base`), worker materialises the base.
- **Wall times are noisy and should not be used to rank arms.** The machine was not idle (load unrecorded at the time; see Provenance; and see the
  min–max spreads; e.g. Z stackfs-thin vs stackfs-nonthin run the identical code path — no pack — yet
  their medians differ by 0.5 s). Roughly: stackfs is 0.7–0.9 s per sync here, dominated by fixed costs —
  ~12 git subprocesses in capture (250–600 ms), three Python interpreter start-ups (client, transport,
  worker) inside the ~100–200 ms "handshake", and `worktree add` (~140–260 ms for 870 files). Pack
  transfer + `index-pack` is 20–70 ms for the thin cases. rsync/tar spend ~1–3 s, mostly per-file work on
  APFS (an unmetered `sh` remote shell measured the same rsync times as `transport.py`, so the proxy is not
  the bottleneck).
- rsync and tar were handed the exact file list for free (computed once, untimed); stackfs's timings include
  computing it (capture). This favours the baselines.
- git-full-pack (no warm mirror) is 8.1–8.2 MiB per run — ~the seed cost every time.

## What these numbers do and do not show

- **Loopback pipes only.** Client and worker are processes on one Mac connected by pipes through a Python
  proxy. Bandwidth is effectively infinite and latency ~0, so wall times say nothing about a real network.
- **No SSH.** No key exchange/handshake round trips, no encryption or SSH channel framing/compression, no
  `ssh` start-up cost. Byte counts are the application protocol only (stderr counted separately; it was 0).
- **No WAN latency.** stackfs needs two round trips per sync (handshake → reply, then pack → ack); rsync's
  protocol has at least as many exchanges (version negotiation, file list, checksums, data, final stats).
  How that plays out on a real link is not measured here.
- **macOS APFS, not Linux.** The worker's `index-pack`/`worktree add` and rsync's/tar's per-file costs ran on
  APFS on an M5 Pro; a Linux worker (ext4/xfs, different page cache) will differ.
- **One ~870-file repository** (~14.5 MiB working tree, 8.2 MiB packed history). Nothing here shows how
  capture (`diff-files`, `ls-files --others`) or `worktree add` scale to 100k-file monorepos.
- The seed cost (8.2 MiB) is paid once per base commit per worker; re-seeding after the user's HEAD moves is
  incremental in principle (thin pack of new history) but was not implemented or measured.
