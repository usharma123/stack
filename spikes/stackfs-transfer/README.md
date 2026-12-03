# StackFS transfer spike (issue #66)

Out-of-tree prototype: run tests from a **live** worktree on a remote Linux
worker by shipping only the delta against a commit the worker already has.
This is a spike, not release code. It has no `stack` subcommand, no
dependencies beyond Python 3 stdlib + system `git`/`rsync`/`tar`, and it must
**not** be merged as-is (see [Packaging](#packaging-this-branch-must-not-merge-as-is)).

| file | role |
|---|---|
| `stackfs_spike.py` | client: `capture --dry-run`, `seed-base`, `sync` |
| `worker.py` | receiver: bare mirror + one detached linked worktree per run, spoken to over one stdin/stdout stream |
| `transport.py` | byte-counting stdio proxy; also usable as rsync's `-e` remote shell |
| `viewlib.py` | shared helpers for tests/bench (expected file view, inventories) |
| `test_acceptance.py` | stdlib `unittest` acceptance suite |
| `test_hardening.py` | regression tests for review round 1 (one or more per finding) |
| `bench.py` | baseline comparison, emits JSON + a Markdown table |
| `RESULTS.md`, `results.json` | recorded benchmark run |

## Running

```sh
cd spikes/stackfs-transfer
python3 -m unittest -v                     # both suites (about 50 s here, throwaway repos only)
python3 bench.py --json results.json       # benchmark (several minutes; temp clone of origin/main)

# by hand, against a throwaway repo (never your real checkout while this is a spike):
python3 stackfs_spike.py capture --dry-run --repo /tmp/r --include 'notes/**' --json
python3 stackfs_spike.py seed-base --repo /tmp/r --worker-root /tmp/w
python3 stackfs_spike.py sync --repo /tmp/r --worker-root /tmp/w --include 'notes/**' --json
```

`--worker-root DIR` runs the local stand-in: `transport.py -- python3 worker.py --root DIR`.
`--worker-cmd 'ssh host python3 worker.py --root DIR'` uses any other command that carries the same
stream. It is still wrapped in `transport.py`, so the bytes are metered the same way. `--meter FILE`
writes the exact wire counts, and `--tap-dir DIR` records the raw bytes of each direction.

## Protocol (one connection per op)

1. client → `{"op":"sync","v":1,"object_format":…,"run_id":…,"base":…,"commit":…,"need_pack":…,"allow_full_pack":…}\n`
2. worker → `{"ok":true,"have_base":…,"have_commit":…,"expect_pack":…}\n`
3. if `expect_pack`, the client streams `git pack-objects --thin --revs --delta-base-offset --stdout`
   (input: `<commit>` and `^<base>`) in frames of 4-byte big-endian length + data, ending with a zero-length frame.
4. The worker receives the pack into a **quarantine** object directory (`<root>/.incoming-*`, outside
   `mirror.git`) with `git index-pack --stdin --strict [--fix-thin]` (alternates = the mirror).
5. The worker validates everything before it migrates the pack into the mirror (renames, `.idx` last):
   - the commit's only parent is the claimed base;
   - `rev-list --objects <commit> ^<base>` finds no missing object (or `<commit>` alone for a full pack);
   - the pack holds no object that is neither reachable from the target nor already in the mirror.
6. Then: `update-ref refs/stackfs/runs/<run_id>`, `worktree add --detach runs/<run_id> <commit>`, and a
   **checkout check**: `git status --porcelain` in the run dir must be empty, and the number of files on disk
   must equal the number of non-gitlink tree entries. On failure the worktree and ref are removed and the run
   is refused.
7. worker → final JSON ack with timings. The client treats a non-zero exit of the worker command or the
   transport as failure, even after an `ok` ack.

The worker treats its input as untrusted:
- The handshake line is at most 4096 bytes.
- Every field is type-checked with exact types: `v: true` is not version 1, and `object_format: []` is a
  JSON error, not a traceback. Unexpected exceptions become a JSON error, never a traceback.
- `run_id` must fully match `[A-Za-z0-9][A-Za-z0-9._-]{0,63}` (`re.fullmatch`, so a trailing newline is
  refused) and must not contain `..`. Object ids must fully match lowercase hex for the declared format.
- Frames are at most 1 MiB each, and an existing `run_id` is refused.
- All field validation happens before anything is created on disk.
- `index-pack --strict` (fsck) refuses tree entries named `.git` (any case) or `..`, duplicate entries and
  malformed objects (tested).
- `have_base` is true only if `refs/stackfs/bases/<oid>` exists. That ref is pinned only after a full
  connectivity check of the base (seed) or of the commit (full-pack sync). A seed pack carrying only the
  commit object is refused and pins nothing (tested).
- A truncated stream (missing terminator) or a refused pack leaves the mirror byte-for-byte unchanged, down
  to directory mtimes (tested).

If the worker lacks the base, it fails clearly, telling you to run `seed-base`. With `--allow-full-pack`
it instead accepts a full non-thin pack of everything reachable from the commit.

Clean tree: the captured tree equals `HEAD^{tree}`, so `commit = base` and no pack is sent. Re-syncing an
identical capture also sends no pack, because the synthetic commit is deterministic and the worker
already has it.

## What a sync materialises (the fidelity claim, precisely)

The run dir contains **what git would commit from this working tree**, plus the opted-in untracked files,
minus the deny list. It is **not** a byte-identical copy of the working tree. Concretely (each case is tested):

- Tracked changes (staged or not) use working-tree content; deletions are deletions; intent-to-add files get
  their working-tree content.
- `.gitattributes` to-git conversions apply exactly as `git add` would apply them: `text eol=lf` turns CRLF on
  disk into LF in the run dir. The blob ids equal `git hash-object <path>` (`test_eol_attribute_normalises_crlf`).
- `core.fileMode=false`: exec bits on disk are ignored (tracked files keep the index mode, new files are
  `100644`), as git would commit them (`test_filemode_false_drops_exec_bit`).
- **skip-worktree**: the index version is captured (git semantics; this is what keeps out-of-cone files
  present in a sparse checkout). If such a file is present on disk *and differs*, a `WARNING` names it
  (`test_skip_worktree_present_and_modified_warns`).
- **assume-unchanged**: a deliberate deviation from `git add -u`. The bit is a performance promise, not
  content, and silently running tests on stale files is the worse failure. The bit is cleared **on the temp
  index only**, so edits under it are captured, and a `WARNING` lists the affected paths. The real index
  keeps its bit (`test_assume_unchanged_edit_is_captured_with_warning`).
- Smudge filters and eol attributes apply again on the worker's checkout, as with any `git checkout`.
- A filesystem difference on the worker can make the checkout lossy (for example `CASE` and `case` on a
  case-insensitive filesystem). The worker detects this and refuses the run
  (`test_w5_case_colliding_names_fail_on_case_insensitive_worker`). A real Linux worker (case-sensitive)
  would *accept* such a tree, and would then materialise both files where this macOS stand-in cannot. That is
  exactly the class of difference the stand-in does not model.

## Capture contract as implemented

**Environment.** Every source-side git process gets an allow-listed environment.
- Kept from the caller: `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `TZ`, `LANG`, `LC_*`,
  `XDG_CONFIG_HOME`, `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`.
- Dropped: every other `GIT_*`, including `GIT_TRACE*`, `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`,
  `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` and `GIT_CONFIG_PARAMETERS`/`_COUNT`.
- Forced: `GIT_OPTIONAL_LOCKS=0`, `GIT_LITERAL_PATHSPECS=1`, `GIT_TERMINAL_PROMPT=0`, `GIT_NO_LAZY_FETCH=1`,
  `GIT_NO_REPLACE_OBJECTS=1`, and `GIT_TRACE2=0`, `GIT_TRACE2_EVENT=0`, `GIT_TRACE2_PERF=0`.
- Decision on caller config: the three config-*selection* variables are honoured on purpose, because
  `core.excludesFile` and `core.attributesFile` must match what the user's own git sees. Config keys that
  could write are neutralised:
  - `-c core.fsmonitor=false -c core.untrackedCache=false -c gc.auto=0 -c maintenance.auto=false -c core.autocrlf=false -c core.splitIndex=false`;
  - trace2 targets via the `GIT_TRACE2*=0` variables above, because `-c` cannot override `trace2.*Target`:
    trace2 reads system and global config "very early" and ignores the command line.
- Hooks and `core.hooksPath` are irrelevant: the capture runs only plumbing that never invokes hooks.
- The transport or worker command gets the caller's environment minus every `GIT_*` variable (so `ssh` still
  sees `SSH_AUTH_SOCK`, for example).
- Tested with `GIT_TRACE`, `GIT_TRACE2*`, `GIT_TRACE_PACKET` and others pointing into the git dir; with
  `trace2.*Target` in a caller `GIT_CONFIG_GLOBAL`; and with `GIT_DIR`, `GIT_INDEX_FILE`, `GIT_WORK_TREE` and
  `GIT_OBJECT_DIRECTORY` pointing at another repo.

Capture also sets explicit `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` (temp), `GIT_OBJECT_DIRECTORY`
(private temp) and `GIT_ALTERNATE_OBJECT_DIRECTORIES` (the real object dir plus its `info/alternates`).

**No path is ever given to git on a line-oriented stdin.**
- Where paths are fed on stdin (`update-index --force-remove`, `--no-assume-unchanged`, `--index-info`,
  `check-attr`), it is always with `-z`. git never C-unquotes NUL-terminated input; it does unquote
  newline-terminated input that starts with `"`.
- Every path git prints is read with `-z` (`ls-files`, `diff-files`, `diff-tree`, `ls-tree`, `check-attr`).
- `cat-file --batch-check` only ever receives object ids.
- The only path given as an argument is `hash-object --path=<p>`, a literal argv value used for attribute
  lookup only.
- The string checked against the deny list is the exact string used to open the file (`O_NOFOLLOW`).

1. **Resolve** (safe in linked worktrees): `--show-toplevel`, `--absolute-git-dir`, `--git-common-dir`,
   `--path-format=absolute --git-path index`, `--git-path objects`, `rev-parse --verify HEAD^{commit}`
   (an unborn HEAD gives a clean error), and the base tree. Before any object is read, a **partial clone** is
   refused: `extensions.partialClone`, `remote.*.promisor=true` or any `objects/pack/*.promisor`. The reason
   is that git would lazily fetch missing objects *into the source repo*. `GIT_NO_LAZY_FETCH=1` is the second guard.
2. **Read the real index once, in Python.** No git process ever reads the real index:
   - Its bytes are parsed (v2/v3/v4) to list extensions. A `link` extension (split index) aborts the capture.
   - The bytes are copied to the temp index, and the real index's mtime is applied to the copy, so git's
     racy-clean detection behaves exactly as it would against the real index.
   - If no index exists, the capture runs `read-tree <base>` into the temp index.
3. **Preflight**, against the temp copy:
   - unmerged entries abort;
   - any dirty or opted-in regular file with a `filter` attribute (for example LFS) aborts;
   - a gitlink only produces a warning (only its recorded SHA is captured);
   - assume-unchanged bits are cleared on the temp copy (see above).
4. **Temp dir**: `mkdtemp` outside the repo, its git dir and its common dir (checked), removed in `finally`.
5. **Deny list** (always wins): `.env`, `.env.*`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa*`, `id_ed25519*`,
   `id_ecdsa*`, `id_dsa*`, `.stack` and anything under `.stack/`.
   - Rules match case-insensitively against every NFC-normalised path component.
   - Denied tracked paths are removed from the temp index with `update-index --force-remove -z --stdin`
     **before anything is hashed**. A final pass runs again just before the tree is built.
   - Denied untracked paths are never read.
   - Tracked denied paths (in base, staged or modified) are reported as `tracked_excluded_by_deny` and also
     raise a `WARNING`. Untracked ones are reported as `excluded_by_deny`. Both include the matching rule.
6. **Fold changes** (a deviation from the brief; see Findings 1, 2 and 8):
   1. `diff-files -z --name-status --no-renames --ignore-submodules=all` on the temp index lists tracked
      changes. It reports intent-to-add entries as `A` and skips skip-worktree entries.
   2. Opted-in untracked files come from `ls-files --others -z [--exclude-standard]`, partitioned in Python
      into denied, included and skipped.
   3. Blob ids are computed **in Python** from the bytes the capture read:
      - files with no to-git conversion attribute are hashed directly;
      - files with `text`, `eol`, `ident` or `working-tree-encoding` set are hashed by
        `git hash-object --path=<p> --stdin`, with those same bytes on stdin, so conversion matches `git add`;
      - symlinks are hashed from `readlink` (Finding 3).
   4. Entries whose content and mode did not change (stat-dirty only) are dropped.
   5. `cat-file --batch-check` checks which objects already exist, read-only. Only the missing ones are
      written, as loose objects in Python (or `hash-object -w --path --stdin` for converted files), into the
      private object dir.
   6. The temp index is updated with `update-index --add -z --index-info` and `--force-remove -z --stdin`.
      No pathspec is ever used.
7. **Tree and commit**:
   - Trees are built in Python from `ls-files -s -z` of the temp index (a test checks they are byte-identical
     to `git write-tree`). Only trees that no object store already has are written, as loose objects in the
     private dir.
   - If the tree equals the base tree, no pack is needed.
   - Otherwise the synthetic commit (fixed author, committer and date; deterministic) is built in Python,
     byte-identical to `commit-tree --no-gpg-sign` (tested). It is written only if absent:
     `commit-tree` would freshen an identical commit already in the source store (Finding 8).
8. **Dry-run** reports `base`, `tree`, `would_send` (`diff-tree -r --no-renames --name-status -z`),
   `excluded_by_deny`, `tracked_excluded_by_deny`, `skipped_untracked`, `warnings` and `bytes_sent: 0`.
   It never constructs a transport (a test asserts this by patching it and watching every spawned process).

The thin pack is built from the private object dir plus alternates. Nothing is written into the source repo.

## Findings that contradict or refine the design

1. **`git add` / `git write-tree` with `GIT_ALTERNATE_OBJECT_DIRECTORIES` mutate the live repo.**
   - When git is asked to write an object that already exists in an alternate, it *freshens* it: it calls
     `utime()` on the existing loose object or on the whole `.pack` file in the real `objects/` dir.
   - This happens for an opted-in file whose content equals an existing blob, a touched-but-unchanged file,
     a revert, or a subtree equal to an existing tree.
   - The test `TestGitBehaviourEvidence.test_write_tree_via_alternates_freshens_real_pack` pins this down
     on git 2.56.1.
   - Mutation check: when the capture writes existing blobs again, both zero-mutation tests fail on the pack's mtime.
   - Hence the "hash without writing, check, write only missing, build trees in Python" path in place of
     `git add -u` and `write-tree`.
2. **Split index cannot be captured with zero mutation.** Any git read of a split index, including
   `GIT_OPTIONAL_LOCKS=0 git status` and reading a *copy* via `GIT_INDEX_FILE`, refreshes the mtime of
   `$GIT_DIR/sharedindex.<sha>` (`TestGitBehaviourEvidence.test_reading_split_index_touches_sharedindex`).
   The capture therefore parses the index bytes in Python and aborts on a `link` extension *before any git
   process reads the index*. `test_split_index_aborts_without_writing` checks with a filesystem-only inventory.
   Old `sharedindex.*` files without a `link` extension in the current index are harmless and not refused.
3. **`git hash-object --stdin-paths` follows symlinks** (it returns the target file's blob). Symlink blobs
   are hashed from `readlink` in Python.
4. **The empty blob and the empty tree are "virtual" in git 2.56**: `cat-file -e` succeeds even when no
   such object is stored. They are always written into the private dir in Python, so the pack can contain them.
5. **Intent-to-add**: `diff-files` reports `-N` entries as `A`, so they get working-tree content (tested).
   **Skip-worktree** entries keep their index content (tested), as with `git add -u`.
6. **openrsync**: macOS `/usr/bin/rsync` is openrsync (protocol 29). The benchmark used the first `rsync` on
   `PATH`, Homebrew rsync 3.5.2 (protocol 33). It probes `--link-dest` with a real hardlink check and records
   what ran. openrsync was not benchmarked.
7. **rsync's remote-shell fds**: the first transport version dropped bytes when a write raised `EAGAIN`, and
   one rsync run (scenario L, `--link-dest`) deadlocked. `transport.py` now forces its stdio to blocking and
   retries on readiness. Any SSH replacement must do the same.
8. **Review round 1 findings, all reproduced as failing tests before the fix:**
   - **`git hash-object --stdin-paths` C-unquotes input lines that start with `"`.** An untracked file
     literally named `".env"` made git hash the real, denied `.env`, which bypassed the deny list. A file named
     `"literal-start` aborted the capture ("line is badly quoted"). Fixed by hashing in Python
     (`TestB1QuotedPaths`).
   - **`commit-tree` freshens too.** A repeat capture whose synthetic commit already exists in the source repo
     (for example after fetching it back) changed the source pack's mtime. Fixed by building the commit in
     Python and writing only if absent (`TestB2NoFreshenOnRepeat`, for loose and for packed objects).
   - **Caller `GIT_TRACE*` variables made git write trace files into the source `.git`.** `-c` cannot disable
     `trace2.*Target` from global config (`TestB3CallerEnv`).
   - **Partial clone: `seed-base` lazily fetched four pack files into the source repo** (`TestB4PartialClone`).
   - Worker: type confusion (`v: true`, `object_format: []` traceback), `$` accepting a trailing newline,
     unverified seeds being pinned, refused or truncated packs left installed, unreachable objects retained,
     a lossy checkout reported as `ok`, and a non-zero worker exit ignored (`TestWorkerHardening`).

## Deny-list caveats (asserted by the tests, not hidden)

- **A secret already committed in the base commit is still in the worker's mirror.** `seed-base` ships the
  base history. The deny list only keeps the *new* content out of the thin pack, the synthetic tree and the
  materialised worktree. `test_deny_list_and_canaries` asserts that the old canary **is** readable from
  `<base>:.env` in the mirror and absent from the run dir.
- **Stripping a tracked file makes it a deletion on the worker**: `git diff base HEAD` in the run dir shows `D .env`.
- A force-staged denied file (`git add -f certs/dev.key`) has its blob in the *real* object store, written by
  the user's `git add`. Stackfs never references it, so it is never packed.

## What the local stand-in proves, and what it does not

It proves:
- capture never writes to the live repo (index bytes, status, refs, object counts, full mtime inventories
  of the git dir and the common dir, the working tree, and no temp leak), for a normal clone and a linked
  worktree, and under hostile caller environments;
- the materialised tree is what git would commit (see the fidelity section);
- denied content never crosses the wire, even through quoted file names;
- the exact number of bytes the protocol needs, both directions.

It does **not** prove anything about:
- SSH (no handshake, encryption, compression or channel framing; stderr would share the channel and is
  counted separately);
- WAN latency and bandwidth (loopback pipes; the protocol needs two round trips);
- Linux filesystems (the worker ran on macOS APFS, which is case-insensitive);
- concurrent syncs to one worker (no locking);
- worker disk growth (runs, refs and stale `.incoming-*` dirs after a crash are never garbage-collected);
- large repos (one repo of about 870 files).

## Known limits

- **Refused by design:** split index, partial or promisor clones, unmerged entries, and dirty or opted-in
  files with a clean filter (for example LFS).
- Paths containing `\n` are no longer refused, but they are untested. Object-dir paths containing `:` are refused.
- `core.symlinks=false`, sha256 repos and sparse *index* (`index.sparse=true`) are untested.
- Nested untracked repositories are skipped. Submodules are captured only as their gitlink SHA, with a warning.
- Files are read whole into memory for hashing (fine for source trees; a real implementation would stream).
- Files with conversion attributes cost one `git hash-object` process each.
- Capture spawns about 12 git processes (roughly 150–600 ms on this machine). A real implementation would batch them.
- `seed-base` sends full history. A shallow seed would be smaller but needs `shallow` handling on the worker.
- The worker uses `GIT_CONFIG_GLOBAL=/dev/null` to imitate a clean remote box. Smudge filters and eol
  attributes still apply on checkout, as with any `git checkout`.
- The worker's post-checkout check (`git status` plus a file count) costs some tens of ms per run. The
  recorded benchmark predates it (see RESULTS.md, "Provenance").
- `TestPackaging.test_cargo_package_list_excludes_spikes` is an **expected failure** (see below).

## Packaging: this branch must not merge as-is

- `npm/package.json` has a `files` allow-list, and the npm package root is `npm/`, so `spikes/` can never be
  in the npm tarball. `test_npm_package_cannot_contain_spikes` checks this, including `npm pack --dry-run`.
- `Cargo.toml` has `publish = false` (tested), but it has **no `exclude`**, so `cargo package --list` currently
  lists `spikes/stackfs-transfer/*`. This is recorded as `@unittest.expectedFailure`.
  - Before anything under `spikes/` can merge, `Cargo.toml` needs: `exclude = ["spikes/"]`.
  - That file is owned by another PR right now, so this branch does not touch it.
