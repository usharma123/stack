---
name: verify-stack-store
description: Model-check the native tool store (src/runtime/store.rs): installs of one entry racing across worktrees and processes, kills mid-install, the download check before unpacking, sealing around the rename, what lookup and verify each hand out, and the sweep of dead stages. Use when changing Store::install, build, lookup, verify, sweep, Scratch, seal, manifest or the fetch checks they rely on.
---

From the repository root, run `.cursor/skills/verify-stack-store/check.sh`, or `verification/check.sh store`. It needs bash, Java 11+, git, curl, sha256sum or shasum, and Cargo. It uses the shared runner in `verification/lib.sh`: the TLA+ v1.7.4 jar is downloaded to `target/verification/tla2tools.jar` on first use and its SHA-256 checked on every run, a cached copy included; `Store.tla` is checked under every config in `expected.tsv` with one worker (a few seconds), comparing each exit code, violated invariant and distinct-state count with the table; then the Rust tests in `rust-tests.txt` run. Set `VERIFY_SKIP_RUST=1` to check the model only, `CARGO="cargo +1.93.1"` to choose the toolchain and `CARGO_BUILD_JOBS` to bound the build. Evidence (each TLC log, `summary.tsv`, `rust.log`, `source.log`) stays under the printed `target/verification/store.*` directory. Read the TLC results with pstack `/statechart`.

## Threat model

The store defends against untrusted archive contents and download bytes, crashes and kills at any point, concurrent cooperating Stack processes, and damage or oddities already in the store tree when Stack looks, which are refused, never followed and never hung on. It does not defend against a process running as the same user that changes the store while Stack works in it: Stack checks paths rather than holding `openat` chains from the root. The model covers the first three; static damage is covered by tests (`lookup_refuses_an_unsealed_entry_a_special_receipt_or_another_identity`, `a_link_in_place_of_a_store_directory_is_refused_and_never_followed`, `a_lock_path_that_is_not_a_regular_file_is_refused_and_never_followed`), and a racing same-user process is out of scope, so `Tamper` is a single change between steps, never one inside a step.

## What it promises

No partial or unverified entry is ever published or handed out, and installs of one entry do the work once. Lookup promises a sealed entry that was verified in full when it was published; detecting a later edit is verify's job, not lookup's.

| Invariant | Promise | Harm if broken |
|---|---|---|
| `LiveInstallsExtractOnce` | Of installs that did not die, at most one downloads and unpacks; the rest wait on the entry's lock and find the entry. | Every worktree downloads the toolchain again, and a second rename fails an install that should have succeeded. |
| `OnlyVerifiedDownloadsPublished` | Nothing that failed its size or digest check against stack.lock is published. A tree unpacked from a bad download gets its own manifest, so no later verify could tell. | A tampered or truncated download runs as the locked tool on every later command. |
| `NoPartialEntryPublished` | An entry appears at its path whole (sealed below its top directory, manifest and receipt in place) and is sealed by the install that renamed it before that install drops the lock; until someone changes it, an unsealed entry is one its install is sealing under the lock, or one left by an install killed before the seal. | Readers find a half-sealed entry with no install holding its lock: refused spuriously, or used while still writable. |
| `NoUnsealedEntryReturned` | No lookup or verify hands out an entry that is not sealed: partial, or made writable since. | A tree anyone with the owner's rights is in the middle of changing goes on `PATH`. |
| `VerifiedEntriesAreUnchanged` | No verify hands out an entry whose content differs from its manifest (a file written, added, removed, chmod-ed or replaced, then sealed again). | A corrupted or modified toolchain passes the deep check. |
| `NoHealthyEntryRefused` | No look refuses an entry that is whole, unchanged and not left by a kill: one an install is sealing, its lock held, is not there yet. | An install or `stack` command racing another worktree's install fails with `store_corrupted`. |
| `DeadStagingSweptBeforeBuild` | While an install builds under the lock, nothing a killed install staged is left. | Stages of killed installs pile up in the store. |

`TypeOK` holds throughout. Three witnesses show the baseline is not vacuous: every install can return the one entry (`WITNESS-AllShareTheEntry`); an install killed after unpacking can be followed by one that succeeds (`WITNESS-RecoveryAfterKill`); and a lookup does hand out an entry its owner edited and sealed again (`WITNESS-LookupMissesResealedEdit`), which is lookup's documented limit, not a bug.

## Action table

| Model action | Rust operation in `src/runtime/store.rs` |
|---|---|
| `Check` | `Store::install`'s first `check` (`Check::Lookup`), without the lock |
| `Lock` | `open_lock` (an existing link, directory or special file refused; opened `O_NOFOLLOW\|O_NONBLOCK` and checked by descriptor) and `lock_exclusive` on `<tool>/<version>/.lock-<platform>-<key16>`, beside the entry in the directory just checked; never deleted |
| `Recheck` | the `check` under the lock; then `sweep` of `<tool>/<version>/` (removes stages and trash in the generated form whose lock file is unheld or missing) and `Scratch::new` for the stage |
| `Download` | `fetch::download` with the artifact's size and SHA-256 (`fetch::stream_via` checks both before returning), then `Extractor::add`; a failure drops the `Scratch`, which removes the stage |
| `Seal` | in the stage: `seal` (links to `LINK_MODE` too), `manifest` (held to its byte limit as it is collected), `write_manifest` and then `write_sealed` for the receipt (flushed, `0o444` set explicitly); the stage's top directory stays writable |
| `Publish` | `fs::rename(stage, entry)` within `<tool>/<version>/`, which fails onto an existing entry, and the parent flushed; the lock is still held (`Point::Renamed` in the tests) |
| `SealTop` | the entry's top directory chmod-ed `0o555` and flushed, still under the lock (`Point::Published`) |
| `Finish` | the entry lock dropped as `install` returns |
| `Crash` | a kill: the kernel releases the flocks, the stage stays |
| `Tamper` | the owner makes the entry writable, changes it, and seals it again or not |
| `Read` | `Store::lookup` (`look`: real store directories down to it, a sealed top directory, a read-only regular receipt naming the key and identity) or `Store::verify` (that, then `verify_tree`: a read-only manifest matching the receipt's digest and path count, and the tree against it). An unsealed top directory sends a reader without the lock to `probe_lock`: the entry's lock taken shared without waiting; held means `Publishing` (nothing there yet), free means look again under it and refuse what is still unsealed. `install`'s second look holds the lock and refuses an unsealed entry outright |

`LookupAccepts` and `VerifyAccepts` are the two verdicts, `Publishing` what the lock probe finds. `Looked` and `Verified` record a hand-out of an unsealed entry, of a changed one, and a refusal of a healthy one.

## Mutants

| Config | Fault | Violates |
|---|---|---|
| `TRUE-SkipHash` | the download is unpacked without its size and digest check | `OnlyVerifiedDownloadsPublished` |
| `TRUE-NoLock` | installs take no entry lock | `LiveInstallsExtractOnce` |
| `TRUE-NoRecheck` | an install that waited on the lock builds without looking again | `LiveInstallsExtractOnce` |
| `TRUE-ReleaseBeforeSeal` | the install drops the entry's lock after the rename, before sealing the top directory | `NoPartialEntryPublished` |
| `TRUE-LookupIgnoresSeal` | lookup accepts any directory at the entry's path, sealed or not | `NoUnsealedEntryReturned` |
| `TRUE-LookupIgnoresLock` | a reader refuses an unsealed entry without probing its lock, so it fails on another install's publication | `NoHealthyEntryRefused` |
| `TRUE-VerifyTrustsReceipt` | verify stops at lookup's checks and compares nothing with the manifest | `VerifiedEntriesAreUnchanged` |
| `TRUE-NoSweep` | a stage left by a killed install is not swept | `DeadStagingSweptBeforeBuild` |

## Bounds and what is outside the model

Three installs of one entry (one key), each downloading once with a good or bad result, at most one tamper, any number of lookups and verifies, and kills at any step before an install returns. Installs of other keys run beside these in the code and are not modelled: their stages are held by their own lock files, which the sweep leaves alone (`staging_without_a_live_holder_is_swept`), and they take other entry locks.

Not covered:

- **The steps of sealing.** `Seal` is one step. In the code it is many (chmods, the manifest walk, two file writes, flushes), all in the hidden stage before the rename; the model relies on nothing reading the stage, which nothing does by name (`a_reader_never_sees_a_partial_entry` checks the stage, the renamed but unsealed entry and the sealed one at each boundary). The top directory is sealed only after the rename because a rename may need write access to the directory moved: macOS before 26 asks for it on every directory rename (XNU `xnu-11417`'s `vn_authorize_renamex_with_paths` checks `KAUTH_VNODE_ADD_SUBDIRECTORY` on it unconditionally; `xnu-12377` only when the parent changes, as Linux's `vfs_rename` does), which failed every install on the macOS 15 CI runners when the stage was sealed first.
- **GC.** `Store::entries` and `Store::remove` (under the entry's lock: the top directory made owner-writable through a no-follow handle, since macOS before 26 renames no directory its owner cannot write, the trash rename, sealed again if that fails, then deletion without following links) are tested (`entries_are_listed_and_removed_for_gc`, `removing_an_entry_never_follows_a_link_at_its_path`, `removing_a_sealed_entry_unseals_only_its_top_directory_under_the_lock`, `a_removal_whose_rename_fails_leaves_the_entry_sealed_and_usable`, `a_removal_killed_before_its_rename_leaves_an_entry_another_removal_takes`) but not modelled; `remove` takes the same lock file beside the entry, found by the directory it lists, so the two agree on a case-insensitive filesystem too (`an_install_and_a_removal_spelled_in_different_cases_share_the_entry_lock`); nothing keeps a running process from an entry being removed: that lease protocol is the GC change's.
- **Two simplifications in `sealed` and the sweep.** The model's `sealed` covers the manifest being in place, but Rust's `lookup` does not check the manifest (only `verify` does): an entry whose manifest was removed later passes lookup, which is lookup's documented limit like any other later edit. `DeadStagingSweptBeforeBuild` assumes the sweep succeeds; Rust ignores a sweep error and builds anyway (a stage it could not remove stays for the next sweep), so the invariant states what a successful sweep guarantees, not that a failing filesystem leaves nothing behind.
- **A kill between the rename and the seal.** The model records it (`killedSealing`) and keeps the entry unsealed; that every later look and install refuses it, and that removing it lets an install publish again, is tested (`an_install_killed_between_its_rename_and_its_seal_leaves_an_entry_that_is_refused`), not modelled as recovery.
- **The staging-lock protocol.** That `locks/staging.lock` (opened by `open_lock`), shared by `Scratch::new` and exclusive in `sweep`, orders every sweep after any owner creating its lock file and directory is assumed, as are: `rename` is atomic and fails onto a non-empty directory; flock is released when a process dies; the manifest records every path, type, mode, size, digest and link target, so any change to a sealed tree is a manifest difference.
- The extractor's own rules (links, special files, bombs, metadata records) are tested in `runtime::archive::tests`, not modelled; so is the receipt's open (`O_NOFOLLOW|O_NONBLOCK`, checked by descriptor), tested by `lookup_refuses_an_unsealed_entry_a_special_receipt_or_another_identity`.

## Rust regressions

`rust-tests.txt` lists the library tests behind the actions: concurrent installs in eight threads and in two processes, each with handshakes at the cold miss and the publication boundary (`Lock`, `Recheck`, `LiveInstallsExtractOnce`); a killed child's stage swept by the next install and stages without a live holder swept while a held one and names outside the generated form are kept (`Crash`, `Recheck`'s sweep); over-limit, short and wrong-digest downloads leaving nothing (`Download`); the stage beside an absent entry just before the rename, the renamed entry not there for readers while its install holds the lock, and a verified entry once sealed (`Seal`, `Publish`, `SealTop`, `NoHealthyEntryRefused`); an install killed between the rename and the seal leaving an entry every look refuses until it is removed (`Crash`, `NoPartialEntryPublished`); lookup refusing an unsealed entry, a writable, linked, FIFO, oversize or foreign receipt (`Read`, `NoUnsealedEntryReturned`); verify naming each of eleven changes made and sealed again (twelve on macOS, where a link's own mode can change), the manifest made writable and the receipt's path count among them (`Tamper`, `VerifiedEntriesAreUnchanged`); and a same-size edit sealed again passing lookup and failing verify (`WITNESS-LookupMissesResealedEdit`).

## Reading a result

A counterexample is a real bug only if each step can happen in the code. Replay it against the action table. If a step cannot happen, fix the model, never weaken an invariant. Modelling errors found while writing it: terminal states first deadlocked TLC (`Terminated` now lets a behavior stop once every install has returned and no lock is held).

## Coverage record

Written against `src/runtime/store.rs` and `src/runtime/fetch.rs` at `7804af33` (the stage renamed before its top directory is sealed, on `mise/runtime-foundation`); the checked lock files and the entry lock beside the entry came at `0c1a46a1`, store directories and verify's metadata checks at `edba8b11`, the lookup and verify split at `e16671bc`, the first store at `4eb1f88d` (SHAs after the rebase onto `mise/native-preset-readiness`). If `install`, `build`, `look`, `verify_tree`, `sweep`, `Scratch`, `seal` or `manifest` change, recheck the action table, the bounds, `expected.tsv` and the Rust list, and record the commit confirmed here. Use `/maintain-formal-verification-skill` to reconcile intervening changes.
