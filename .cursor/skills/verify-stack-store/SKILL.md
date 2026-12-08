---
name: verify-stack-store
description: Model-check the native tool store (src/runtime/store.rs): installs of one entry racing across worktrees and processes, kills mid-install, the download check before unpacking, atomic publish, and a changed entry refused on reuse. Use when changing Store::install, build, check, sweep_staging, Staging, tree_digest or the fetch checks they rely on.
---

From the repository root, run `.cursor/skills/verify-stack-store/check.sh`, or `verification/check.sh store`. It needs bash, Java 11+, git, curl, sha256sum or shasum, and Cargo. It uses the shared runner in `verification/lib.sh`: the TLA+ v1.7.4 jar is downloaded to `target/verification/tla2tools.jar` on first use and its SHA-256 checked on every run, a cached copy included; `Store.tla` is checked under every config in `expected.tsv` with one worker (a few seconds), comparing each exit code, violated invariant and distinct-state count with the table; then the Rust tests in `rust-tests.txt` run. Set `VERIFY_SKIP_RUST=1` to check the model only, `CARGO="cargo +1.93.1"` to choose the toolchain and `CARGO_BUILD_JOBS` to bound the build. Evidence (each TLC log, `summary.tsv`, `rust.log`, `source.log`) stays under the printed `target/verification/store.*` directory. Read the TLC results with pstack `/statechart`.

## What it promises

The store hands out an entry only if it is exactly what a verified install published, and installs of one entry do the work once.

| Invariant | Promise | Harm if broken |
|---|---|---|
| `LiveInstallsExtractOnce` | Of installs that did not die, at most one downloads and unpacks; the rest wait on the entry's lock and find the entry. | Every worktree downloads the toolchain again, and a second rename fails an install that should have succeeded. |
| `OnlyVerifiedDownloadsPublished` | Nothing that failed its size or digest check against stack.lock is published. A tree unpacked from a bad download gets its own digest in its receipt, so no later lookup could tell. | A tampered or truncated download runs as the locked tool on every later command. |
| `NothingTamperedIsUsed` | An entry changed after install (a file written, added, removed, chmod-ed or replaced) is never handed out. | A corrupted or modified toolchain on `PATH` with no error. |
| `NoPartialEntryObserved` | Whatever is at an entry's path is whole, so no lookup refuses an entry no one changed. | Spurious `artifact_mismatch` for readers that look while an install publishes. |
| `DeadStagingSweptBeforeBuild` | While an install builds under the lock, nothing a killed install staged is left. | Staging directories of killed installs pile up in the store. |

`TypeOK` holds throughout. Two witnesses show the baseline is not vacuous: every install can return the one entry (`WITNESS-AllShareTheEntry`), and an install killed after unpacking can be followed by one that succeeds (`WITNESS-RecoveryAfterKill`).

## Action table

| Model action | Rust operation in `src/runtime/store.rs` |
|---|---|
| `Check` | `Store::install`'s first `check`, without the lock |
| `Lock` | `lock_file` and `lock_exclusive` on `locks/<tool>-<version>-<platform>-<key16>.lock` |
| `Recheck` | the `check` under the lock; then `sweep_staging` (removes staging whose lock file is unheld or missing) and `Staging::new` |
| `Download` | `fetch::download` with the artifact's size and SHA-256 (`fetch::stream_via` checks both before returning), then `Extractor::add`; a failure drops `Staging`, which removes the directory |
| `Seal` | `seal`, `tree_digest` and `write_receipt` (flushed) inside `staging/<name>/tree` |
| `Publish` | `fs::rename(tree, entry)`, which fails onto an existing entry |
| `Finish` | the entry lock dropped as `install` returns |
| `Crash` | a kill: the kernel releases the flocks, staging stays |
| `Tamper` | any change to the published tree after install |
| `Read` | `Store::lookup` (`check`): the receipt must name the key, and `tree_digest` must equal the receipt's |

`Accepts` is `check`'s verdict: a published entry with its receipt whose tree is unchanged. `Looked` records a lookup that handed out a tampered entry or refused an unchanged one.

## Mutants

| Config | Fault | Violates |
|---|---|---|
| `TRUE-SkipHash` | the download is unpacked without its size and digest check | `OnlyVerifiedDownloadsPublished` |
| `TRUE-TrustReceipt` | a lookup trusts the receipt and skips the tree digest (corrupt-on-reuse accepted) | `NothingTamperedIsUsed` |
| `TRUE-NoLock` | installs take no entry lock | `LiveInstallsExtractOnce` |
| `TRUE-NoRecheck` | an install that waited on the lock builds without looking again | `LiveInstallsExtractOnce` |
| `TRUE-PublishBeforeReceipt` | the tree is renamed into place before its receipt is written | `NoPartialEntryObserved` |
| `TRUE-NoSweep` | staging left by a killed install is not swept | `DeadStagingSweptBeforeBuild` |

## Bounds and what is outside the model

Three installs of one entry (one key), each downloading once with a good or bad result, at most one tamper, any number of lookups, and kills at any step before an install returns. Installs of other keys run beside these in the code and are not modelled: their staging is held by its own lock file, which `sweep_staging` leaves alone (`staging_without_a_live_holder_is_swept`), and they take other entry locks. Assumed rather than checked: `rename` is atomic and fails onto a non-empty directory; flock is released when a process dies; `tree_digest` changes whenever a file under the entry is written, chmod-ed, linked, added or removed (change times only the kernel sets; on whole-second filesystems after the `SETTLE` wait); the sweep's `staging.lock` orders a sweep after any install that is creating its staging. The extractor's own rules (links, special files, bombs) are tested in `runtime::archive::tests`, not modelled; so is root rewinding change times, which the store does not defend against.

## Rust regressions

`rust-tests.txt` lists the library tests behind the actions: concurrent installs in eight threads and in two processes (`Lock`, `Recheck`, `LiveInstallsExtractOnce`), a killed child's staging swept by the next install and staging without a live holder swept while a held one is kept (`Crash`, `Recheck`'s sweep), over-limit, short and wrong-digest downloads leaving nothing (`Download`), a reader at the moment before the rename finding no entry while the whole tree and receipt are in staging (`Seal`, `Publish`), and an entry changed in seven ways refused on lookup and on install (`Tamper`, `Read`).

## Reading a result

A counterexample is a real bug only if each step can happen in the code. Replay it against the action table. If a step cannot happen, fix the model, never weaken an invariant. Modelling errors found while writing it: terminal states first deadlocked TLC (`Terminated` now lets a behavior stop once every install has returned and no lock is held).

## Coverage record

Written against `src/runtime/store.rs` and `src/runtime/fetch.rs` at `a489adeecf20` (the store's first commit, on `mise/runtime-foundation`). If `install`, `build`, `check`, `sweep_staging`, `Staging` or `tree_digest` change, recheck the action table, the bounds, `expected.tsv` and the Rust list, and record the commit confirmed here. Use `/maintain-formal-verification-skill` to reconcile intervening changes.
