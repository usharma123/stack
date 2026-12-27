# Service data: init tasks and snapshots

A new checkout starts with empty databases. Two things get it to a usable one:

- **Init tasks** run your migrations and seeds, once for each new database, as part of `stack up`.
- **Snapshots** copy a migrated, seeded database from one checkout so other checkouts of the
  same project can start from it instead of running init again.

With [authenticated local endpoints](local-endpoints.md), a physical PostgreSQL copy
can contain the salted SCRAM verifier in the role catalog and WAL. Restrict access to
snapshots, moved data and backups. Stack installs a fresh verifier before serving an
authenticated restore. Starting the same data in legacy mode allows trusted connections.

## Worked example

```toml
# stack.toml
[services.postgres]
preset = "postgres"
version = "17"
init = ["migrate", "seed"]          # run in this order, once per database

[tasks.migrate]
run = "uv run alembic upgrade head"
inputs = ["alembic.ini", "migrations/**/*.py"]
services = ["postgres"]

[tasks.seed]
run = "uv run python -m app.seed"
inputs = ["app/seed.py", "seed.sql"]
services = ["postgres"]
```

On `main`:

```sh
stack compile
stack up                       # starts postgres, verifies it, then runs migrate and seed
stack up                       # init is done for this database: nothing runs
stack snapshot save seeded     # stops postgres, copies its data, starts and verifies it again
```

In a new worktree:

```sh
git worktree add ../feature && cd ../feature
stack compile --locked
stack up --from-snapshot seeded   # copies the snapshot in before the first start; no init runs
stack status                      # postgres: ready, verified instance; init done
```

The worktree has its own copy of the data, on its own port, verified as its own instance.
Changes there never reach `main`'s database.

## Init tasks

Init tasks and a service's [`setup`](bundles.md) are different hooks. `setup` runs before
every start of the service, before it listens, so it must be safe to repeat (`uv sync`, an
idempotent migration run from the service that needs the database). Init tasks run once per
database, after the service is up and verified, so they can reach it: migrations and seed data
that must not run twice.

A service lists the names of `[tasks.*]` under `init`. Ordinary `up` verifies every service,
then runs each service's pending init tasks in the order listed. Each task runs like
[`stack run <task>`](commands.md#run) with the stack's environment and the secrets it
declares. Stack captures output and refuses secret values under 8 bytes.
Init tasks count against `up`'s `--timeout`, and each
appears in `up`'s steps as `{"step": "init", "detail": {"service", "task", "exit_code"}}`.
`up`'s result reports each service under `init`: its `status`, the tasks it `ran`, and
`resumed_after` when it continued an earlier attempt. During a
[prepared build](#prepared-databases), application services start after the database copy.

- **Once per database.** Stack records completion per checkout and service, in its machine
  state (never inside the data directory). Stack records the resolved path, device, inode
  and, where available, creation time, along with a digest of the init list and task
  definitions and declared inputs. When a preset starts with a missing or empty data directory, Stack treats it
  as a new database even if the filesystem reuses an inode. Older records without creation
  times still apply to existing databases.
- **Purge and move.** `stack down --purge` forgets the record of each service whose data it
  removed, so the next `up` initialises the new database; data it kept keeps its record.
  `stack gc --reclaim-data` does the same for a deleted checkout. `stack mv` carries the
  records to the new path with the data, so a moved database is not initialised twice.
- **Failures.** A failing task fails `up` with `init_failed`, naming the service and task, with
  its exit code and the end of its output. In an ordinary startup, services stay running
  and verified. The next `up` resumes from the failed task, skipping tasks that completed with unchanged
  definitions and inputs. If an init task's definition changes between startup and
  planning that task, Stack stops before running it and leaves it incomplete. Retry
  `stack up` to use the current definition.
- **Changes.** If the init list, a task or its inputs change after completion, `status`
  reports `stale` and ordinary `up` warns. A `run` or `exec` that requires the service
  still runs, with or without `--up`. The warning names the service and the fix on stderr
  and in JSON `data.warnings`. [Prepared startup](#prepared-databases) refuses stale init.
  Run `stack up --reinit <service>` to keep the data and rerun the whole list. Make
  migrations idempotent, as `--reinit` runs every task again.
- **Existing databases.** Adding `init` to a project whose checkouts already have data runs the
  list once on each of them at the next `up` (they have no record yet). Use `--no-init` to skip
  it there.
- `stack up --no-init` runs no init task. `--reinit <service>` (repeatable) runs that service's
  list again from the first task. They cannot be combined.
- **Services without a data directory** (a `run` command) are keyed by checkout and service:
  their init runs once per checkout, until `--reinit`.

`stack status` reports each service's `init`:

| State | Meaning |
|---|---|
| `done` | every task ran against this data directory with the current definitions and inputs |
| `pending` | init has not completed against this data directory, or it does not exist yet |
| `failed` | a task failed; the next `up` resumes from it |
| `stale` | init completed, but the list, a task or an input changed since; `up --reinit <service>` |
| `none` | the service declares no init tasks |

`status` stays `healthy` whatever the init state: it describes the running services.

### Tracking migrations and seed files

Add `inputs = ["migrations/**", "seed.sql"]` to a task to include files in its init
record. Stack hashes the relative path, contents and executable bit of each matching file
once, in sorted order. Adding, removing, renaming or editing a match makes completed
init `stale`. A task without inputs keeps its original definition-only digest.

Patterns start at the checkout root, even for tasks defined in bundles. Use `*` and `?`
within a path component and `**` for recursive matches. For example, `migrations/**/*.sql`
includes SQL files directly under `migrations` and below it. Untracked and Git-ignored
files count. Stack skips `.git`, `.stack`, `__pycache__` directories, `*.pyc` and `.DS_Store`.
Patterns that name these ignored paths explicitly are invalid. Keep other generated
files outside the patterns.
Use regular files and directories only. Absolute paths, `..`, symlinks and special files
are refused. Every pattern must match at least one file at compile time and when Stack
checks init. A typo or a pattern that loses its last match gives `init_invalid`.

Stack checks each task's inputs before and after it runs. If they change, startup
fails and the next attempt reruns that task. The error lists up to eight added,
removed or changed paths relative to the checkout and counts any others. A prepared
build also checks the inputs before publication. These checks compare observations
at those points and cannot catch an edit that is undone between them.

Restoring a snapshot keeps the digest the database actually completed. If this worktree
has a new migration, `stack up --from-snapshot seeded` copies the old schema, reports
`stale` and warns. Inspect the change before running `stack up --reinit postgres`.
A plain `stack snapshot restore seeded` gives the same result on the next `stack status`.

### Validation and composition

`compile` (and every command that compiles) fails with `init_invalid` when an init list names a
task no layer defines, lists a task twice, or names a task whose `services` list leaves the
service out (`services = []` included; a task with no `services` list requires every service and
is allowed, and makes [`run --up`](commands.md#run) start them all), or when an init-only table names a service no layer defines.

`init` is composed as its own key, apart from the rest of the service definition, so it never
restarts a running service:

- A bundle may declare `init` on its services, naming tasks it or another layer defines.
- A table that sets only `init` adds it to a service another layer defines:
  `[services.postgres]` with just `init = ["migrate"]` in `stack.toml`.
- Two layers that set different lists conflict (`conflict`, kind `init`). Resolve it with
  `[override.services.<name>] init = [...]`; an override table with only `init` keeps the
  service's definition, and `init = []` removes the list.

`stack inspect` lists each init list under `init`, with the layer it came from.

## Prepared databases

Declare every migration, seed and other file that can affect init under the task's
[`inputs`](#init-tasks). In each new worktree, run either of these commands.

```sh
stack up --prepared
stack run --up --prepared test
```

Stack looks for a matching snapshot in the [project's store](#which-checkouts-share-snapshots).
The `prepared` step in `stack up --json` reports one of three outcomes.

- **`built`** means that this checkout started fresh, ran init, stopped the databases to copy
  them and verified them again after restarting. Only then does Stack publish the snapshot.
  Checkouts waiting for the same key share that build. One too large to stay beside newer
  builds within the 20 GiB below may be rebuilt. If the builder exits or fails before
  publishing, another waiter can build. After waiting, Stack rechecks the manifest, lock
  and inputs. A changed configuration restarts startup within the same deadline. The
  idle lease starts after the save and restart finish.
- **`hit`** means Stack verified and restored the snapshot before first start. Its markers
  satisfy init. Each worktree gets its own writable copy.
- **`existing`** means at least one covered data directory already exists and Stack kept
  the entire set. It retries failed init and never publishes existing local data.
  Data put back while the command waits for the snapshot store counts as existing. If data
  appears later, startup fails with nothing published or mixed with a snapshot, and the
  next one keeps that data. A build publishes only database directories it made itself.

Both commands cover all PostgreSQL and Redis databases in the checkout. A task's
`services` list determines which checks the task requires. With `--prepared`, `run --up`
starts the whole stack. If any covered init is stale, both prepared commands fail with
`init_stale` before running the requested task. Choose how to handle local rows.

- To **keep the data**, run `stack up --reinit <service>` for each stale service,
  then retry. The init tasks themselves can change the data.
- To **discard local rows in all prepared databases of this checkout**, including
  those with current init, use `stack up --prepared --replace-stale` or
  `stack run --up --prepared --replace-stale test`. This option requires `--prepared`
  and has no effect when no covered init is stale. Pending or failed init alone
  never authorizes replacement. Stack treats init as pending when a stopped
  database's directory has been emptied in place.

On a miss, one builder runs init against empty temporary databases. Stack uses the
same verified generation and journaled replacement as `snapshot restore`. If interrupted,
run `stack up` to stop any temporary databases and finish or roll back the entire set
before starting services. A `built` or `hit` result with `replaced_stale: true` means
the replacement took place. After an interruption, `stack down --purge` resolves
the swap before removing the data. If init fails in a temporary database, the next
startup cleans it up. If you delete the checkout first, `stack gc` removes the
temporary data once it confirms the services have stopped. A retry with
`--replace-stale` builds from empty again on a miss.

While a checkout builds a snapshot, other `run`, `exec`, `env` and service-changing
commands there return retryable `session_busy`. This includes MCP and commands with
`--up`. The guard lasts through publication or failure and releases if the builder
dies. Other checkouts, `status` and `logs` remain available.

During a prepared build, an init task can use `stack exec -- command` directly.
For a nested `stack run apply`, Stack checks that the snapshot key covers `apply`
before running it. If `migrate` calls `apply`, add `stack.toml` to the `inputs` under
`[tasks.migrate]` or list `apply` in a prepared database's `init`.
Listing it also runs it as a separate init step. An unmodified bundle task is
already covered by the bundle hash. A project override needs the same coverage
as any other project task. Ordinary startup has no such restriction.

On a build, Stack starts the covered databases first. Application setup and processes
start only after the copy. Init tasks that omit `services` can use the databases at
this stage. When applications start later, list the databases a nested task needs
in its `services` so it does not require those applications. Stack refuses a build
if a covered database depends on an application or an init task explicitly requires
one. Keep other clients disconnected during a build.
Stack cannot detect programs that connect directly to a database port outside Stack,
including clients that saved an endpoint earlier. Their writes can enter the snapshot.

The key includes the ordered init lists, task definitions and input digests, service definitions
(including setup), declared environment, tool and bundle identities, locked releases and
artifacts, platform, execution policy and Stack version. Stack hashes the declarations
of `{{project_root}}` and `{{bundle_dir}}` before expanding them to local paths. Assigned
ports and instance tokens stay out of the key.
Use this mode only for reproducible init. Declare files read by scripts and setup too. Stack
cannot infer dependencies on ambient variables, remote data, time or unpinned programs.
Every init task must have non-empty `inputs`. Only PostgreSQL and Redis preset data can
be prepared. Stack refuses secret grants to init tasks or service processes because a value
could affect or end up in the shared database. Keep sensitive data out of the inputs as well.

`stack snapshot list` shows automatic entries as `prepared-…` with a `prepared_key` in JSON.
Remove one by name with `stack snapshot rm <name>`. Each project's automatic builds may hold
20 GiB together. When a new build is published, Stack removes the least recently used ones
beyond that, never the new build or one being restored. Publishing or restoring a build counts
as use. Size is the sum of the `bytes` that `stack snapshot list --json` shows for each service,
the logical length of its files. Builds that share blocks as filesystem clones each count in
full, so they usually take less disk space than this. Named snapshots are independent, even
ones whose names begin with `prepared-`, and do not count. A build uses a directory on a
cloning filesystem and a packed image when copying was necessary. Allow space for a staging
copy and image. On a filesystem without cloning, building therefore needs room for a further
full copy of the data beyond what is kept.
`--prepared` cannot be combined with `--from-snapshot`, `--no-init` or `--reinit`.

## Snapshots

```sh
stack snapshot save <name> [--service S]... [--force] [--packed]
stack snapshot restore <name>
stack snapshot list
stack snapshot rm <name>
```

The MCP tools are `stack_snapshot_save`, `stack_snapshot_restore`, `stack_snapshot_list` and
`stack_snapshot_rm`, and `stack_up` takes `from_snapshot`, `prepared`, `replace_stale`,
`no_init` and `reinit`.

For repeated restores on a worker without native file clones, try
`stack snapshot save seeded --packed` or set `packed` to true in
`stack_snapshot_save`. Restore it with the usual `stack up --from-snapshot seeded`.
The default directory layout can use filesystem clones and works with older Stack versions.
A packed save writes a separate image, so allow space for the staging copy and the image
during the save. Each restore writes independent files and reports `copy`. Benchmark both
layouts on your worker before switching.

- **What is copied.** The data directories of the project's `postgres` and `redis` preset
  services (`--service` narrows it). Other services cannot be snapshotted
  (`snapshot_unsupported`), and neither can a data directory holding a symbolic link, such as a
  Postgres tablespace outside it, or a mount: a data directory must be one filesystem, and
  anything under it on another mount (another filesystem, a bind mount of the same one, or a
  single file mounted over) is refused with `snapshot_unsupported`, naming the entry. A mount
  there when the command starts is refused before anything is copied: `save` checks every
  chosen service's data directory, `restore` the snapshot's data on the snapshot's own mount
  (`data/<service>` mounted over is refused too). One that appears while copying is refused
  when a check finds it: after each copy, or when a copy fails; the copies are then removed
  (as far as they can be: one that cannot be removed is left where it was made) and nothing is
  saved or replaced.
  On Linux, where the kernel names each mount, the mount ids decide, so a file on an overlay
  root whose device differs from its directory's (`xino=off`) is not taken for a mount; this
  applies to data removal (`gc --reclaim-data`, old data after a restore) as well.
- **Only the recorded directory.** The data directory is the one `up` recorded for this
  checkout (the record `stack gc --reclaim-data` and `stack mv` use): the supervisor must name
  it, it must still be the same directory, reached with no link followed, and carry this
  checkout's marker. Anything else fails with `snapshot_failed` or `snapshot_unsupported`, and
  nothing is copied or replaced. After a restore the record names the new directory, and the
  old data is removed as `gc --reclaim-data` removes data: reached from `/` with no link
  followed, only while it is still the directory the journal recorded (device and inode), and
  never across a mount inside it (it is left where it was set aside, `.<name>.stack-old` or
  `.<name>.stack-restore`, instead).
- **Only while stopped.** `save` and `restore` take the project lock, stop the affected
  services if they run, and the services that `depends_on` them, and confirm they are gone, as
  `stack restart` does. They check that the supervisor agrees, copy, then start them again (each
  service's `setup` first, dependencies before dependents) and verify each one, reporting every
  step. Restart and verification get a fresh 10 minutes even if the copy took longer or
  failed. An incomplete restore (`restore_incomplete`) leaves the affected services stopped
  until recovery. Services that were not running stay stopped. A stale or half-finished
  session is refused with `session_stale` (run `stack up` first), and running commands with
  `session_busy`.
- **Copy-on-write** where the filesystem supports it: `clonefile` of the whole directory on
  APFS (`restore`: of each directory in it), and on Linux a reflink of each file (`FICLONE`) on Btrfs and XFS (`reflink=1`). Each
  copied service reports how in its `copy` field: `clonefile` or `reflink` when the filesystem
  accepted a clone of every file (on macOS also when the directory could not be cloned at
  once but each file could), or `copy`. A clone shares the original's blocks, though a
  filesystem may still keep a very small file's data inline rather than share it (Btrfs).
  A `copy` adds a warning naming the service and the total length in bytes of the files
  copied without cloning (`warnings` in `--json`, `warning:` lines on stderr otherwise).
  Stack counts a file as copied only when the transfer cannot clone it. The logical size
  includes holes in sparse files. On Linux and macOS, Stack keeps holes
  where the filesystems support it, so a copy can take less space than the warning reports.
  Otherwise it writes the holes as zeroes. The directory layout on macOS also keeps extended
  attributes and modification times, except a restored data directory's own. The packed layout preserves file contents and permission
  bits, including sticky and setgid directories. It omits extended attributes and modification
  times and refuses special mode bits on regular files. Stack refuses a mount nested inside a data directory (see
  above). A clone cannot cross volumes, so
  keep `$STACK_STATE_DIR` (which holds the snapshots) and the data directories on one volume;
  `stack doctor`'s `storage` check tells you whether they can clone. Files describing one run of a server (`postmaster.pid`,
  `postmaster.opts`) are left out.
- **Restoring replaces atomically, every service or none.** Before anything is copied, each
  existing data directory is checked to be no mount point itself and to hold no mount; one
  that does is refused with `snapshot_unsupported`, every service unchanged, with no copy and no
  journal left (unmount it, then retry). They are checked again once every copy is made and
  before any swap, as held and by name; found then, the copies are removed (as far as they
  can be), nothing is replaced and every service is unchanged. A mount there (at the data directory itself, or
  inside it) is `snapshot_unsupported`; a data directory replaced, or covered by another
  directory mounted over it, since it was checked is `snapshot_failed` ("replaced since it was
  checked"). Where there was no data directory, a mount point put there since is
  `snapshot_unsupported`, and anything else put there `snapshot_failed`. After that last check,
  only the data directory itself is checked again, as it is swapped: a mount that blocks the
  swap makes it fail and the restore roll back; a mount added inside it moves aside with the
  old data, which is then kept (`old_data_kept`), never removed across the mount. Each
  service's snapshot data is
  copied to a sibling of its data directory before any is replaced (a copy that fails removes
  the copies: nothing changed). A journal (`$STACK_STATE_DIR/init/<checkout>.restore.json`)
  records each swap, with the copy's directory (device and inode), before the copies are filled.
  Then each data directory,
  held open and checked as `up` recorded it and on its parent's mount, is exchanged with its
  copy in one step (`renameatx_np`/`renameat2`; two renames where the filesystem has no
  exchange). The old data
  is kept until every service's copy is in place; only then, once the checkout is shown to be
  the one that restored and each copy and record to be as the restore left them, are the init
  markers written (in one write), the record bound to the new directories and the old data
  removed. Otherwise the journal and the old data stay (`restore_incomplete`, the services that
  no longer match listed as `manual_recovery`). The snapshot is read again under the store's
  lock once its services are stopped: one replaced meanwhile (a `save --force` from another
  checkout) is refused with `snapshot_failed` before anything is replaced. The restore holds the
  snapshot directory it chose open until then, so a newer save cannot pass for it, even one of
  the same second and services on a filesystem that reuses the freed directory's inode.
- **A failed restore says what it changed.** A swap that fails puts back every service it
  replaced, judged by which directory is where: the error (`snapshot_failed`) lists each
  service as `unchanged` or `rolled_back`, and nothing is recorded as restored. A service that
  cannot be put back keeps its old data where it is: the error is `restore_incomplete`, listing
  that service as `manual_recovery` with where its old data (`old_data`) and the restored copy
  (`restored_copy`) are, and the journal. Its services are left stopped (`left_stopped`), never
  started on that data, and `up` refuses to start them until the restore is finished: move the
  old data back as details say and remove the journal.
- **An interrupted restore is finished before anything else touches the data.** The next
  `snapshot save`, `snapshot restore` or `up` of the checkout (its `recover_restore` step)
  undoes a restore interrupted before every copy was in place, and records one interrupted
  after, provided every service its journal names is confirmed stopped, whichever services
  the command named: `snapshot save` and `restore` stop those too, and a journaled service
  `stack.toml` no longer defines must already be shown not to run (`stop_unconfirmed`
  otherwise). `restart` refuses with `restore_incomplete` while such a journal exists. A
  restore interrupted while still copying has replaced nothing: its partial copies are removed
  then, by `down --purge`, or by `gc` once the checkout is deleted. Only the directories the
  journal recorded are removed. Anything else at such a path stays and is reported as
  `left_in_place`. If every service's data is back but a copy or the journal cannot be removed,
  the journal stays too (`restore_incomplete` with the copy as `restored_copy`, or data kept by
  `gc`). There is no data to move: fix the permissions of what the error names, then retry.
- **Saving publishes whole.** `save` builds the snapshot in a staging directory of the store
  and writes its `meta.json` last. `save --force` then exchanges it with the published
  snapshot in one step where the filesystem can (`renameatx_np`/`renameat2`; the step reports
  `publish: exchange`), so the name always holds a complete snapshot. Elsewhere the old one is
  renamed aside (`.old-<name>-…`) first (`publish: rename`). If Stack is interrupted between the
  two renames, `snapshot list`, `restore` and `up --from-snapshot` read the generation set
  aside, and the next snapshot operation moves it back before it removes any staging directory.
  A generation counts only when its `meta.json` parses and names it, so damaged metadata at the
  name never hides, or has removed, a valid generation set aside; a read or rename that fails
  is reported, with what was set aside kept. A staging directory whose owning process still
  runs is never removed.
- **Checking the stored copy.** With the default layout, `save` records the staged
  files and directories in a separate `manifest.json`. Each service's entries are sorted by
  raw relative path bytes. Paths are UTF-8 strings or, for other byte sequences, objects
  with a `hex` field. The service directory itself is `.`. Each entry records its kind, size,
  permission and special mode bits, and modification time to the nanosecond.
  `meta.json` stays at format 1 and includes `manifest_digest`, the SHA-256 of the exact
  manifest bytes. `snapshot list` reads only the summary metadata.

  A packed snapshot uses format 2. Its hashed manifest indexes the files, modes and
  data ranges of each service in one read-only image. Zero-filled blocks can become
  holes. Stack checks the image's device, inode, size, permissions, link count and
  timestamps before and after extraction. The index is limited to 32 MiB and directories
  to 128 levels. The image stays in the local store. Moving it or copying it to another
  machine invalidates its identity. Older versions reject format 2.

  Both `snapshot restore` and `up --from-snapshot` check the digest and the stored data
  before copying anything, including services that `up` would skip. A missing, changed or
  linked manifest, a mismatch in the stored data, or an unsupported format fails with
  `snapshot_invalid`. No service data is restored. Older format-1 snapshots without a
  digest still restore without this check.

  This catches accidental changes without reading database files for checksums. An edit
  that keeps the same size, mode and modification time can go undetected, and someone
  who can rewrite the metadata can replace the digest. Moving the store to a filesystem
  with coarser timestamps can invalidate a snapshot. Stack compares times in the store
  only, since a Linux restore can change them on the new copy.
- **Compatibility.** A snapshot records each service's preset and the exact release
  `stack.lock` pinned. Restoring into a different preset or major version fails with
  `snapshot_incompatible` before anything stops.

  Stack 0.1.27 can list, copy and remove an indexed snapshot. It recognises only the
  older service version marker, so it cannot restart a service whose restored data has
  only `.stack-daemon-version`. Use Stack 0.2 to start that data.
- **Init: restored data replays what its source would have.** A snapshot records the init state
  of each service's data when it was saved, and a restore gives the restored data that state,
  never more:
  - saved with init `done` (or `stale`): restored data counts as initialised for the init list
    and task definitions and inputs it ran with. The state is `done` if they match, `stale`
    otherwise. No init task runs (until `up --reinit`).
  - saved with init `failed` after completing some tasks (`init_resume` in the snapshot's
    metadata): restored data is `failed`, and the next `up` resumes from the failed task,
    skipping the completed ones whose definitions and inputs have not changed, as it would have
    in the checkout it was saved from.
  - saved `pending`, or failed before completing a task: restored data has no init marker, and
    the next `up` runs the whole init list against it.

  The marker names the restored directory, so a data directory recreated later runs init again.
  A restore that fails or is rolled back leaves every marker as it was.

### `up --from-snapshot`

`stack up --from-snapshot <name>` restores each snapshotted service whose data directory does
not exist yet, before the service first starts, and then starts and verifies as usual. A
service that already has data keeps it (the `restore_snapshot` step lists it under `skipped`),
so the same command can run every time a checkout is created. A missing, incompatible or
damaged snapshot fails before anything starts (`snapshot_not_found`, `snapshot_incompatible`
or `snapshot_invalid`).

### Which checkouts share snapshots

Snapshots live in Stack's machine state (`$STACK_STATE_DIR/snapshots/<project id>/`), keyed by
project rather than by checkout path:

- In Git, the project is the repository's common directory (shared by a clone and all its
  worktrees) plus the path of `stack.toml` inside the checkout, so two Stack projects in one
  repository keep separate snapshots. Separate clones of the same remote are separate projects.
  If Git fails or times out, Stack checks the local Git directories to recover the same
  identity for a regular repository or linked worktree.
- Outside Git, the project is the checkout directory itself.

`stack snapshot list` shows the project identity it used.

### Identity after a restore

Stack verifies Postgres and Redis by asking the server for its data directory and comparing it
with the one the supervisor reports for this checkout. Neither server stores that path in its
data: Postgres takes it from `-D` and Redis from `--dir` when they start. Restored data lives
at the restoring checkout's own path, so the server reports that path and verifies as this
checkout's instance, not the one that saved it. Identity tokens of probed services are kept in
Stack's machine state per checkout, never in a data directory.

## Where data directories live

Stack runs the presets itself and owns their data. A checkout's data directory is
`$STACK_STATE_DIR/data/<checkout key>/<service>` (by default under `~/.local/state/stack`),
keyed by the checkout's path. The supervisor creates it on the service's first start (for
Postgres, a copy of what `initdb -U postgres --auth=trust` writes under the pinned `C.UTF-8`
locale, put in a sibling directory renamed into place; see *Postgres templates* below) and
records the preset and major version in it (`.stack-daemon-version`); it reuses the directory
afterwards only while the major version matches, and refuses it otherwise, kept as it is. A
directory an older Stack initialised has that record under its older name, which Stack still
reads (and never writes); if both are there they must agree. It also refuses to initialise data
with a server whose major version is not the one stack.lock pins (one found on PATH because the
pinned release is not installed). Stack records the directory for the checkout when `up` claims
it. Snapshots copy and replace only that recorded directory. `stack down` and `stack gc` keep
data directories unless asked to remove them (`down --purge`, `gc --reclaim-data`).

For the `redis` preset, which runs Valkey 8, the record says so (`redis:valkey-8`). Data that
Redis wrote (recorded as `redis:7`, say) is never opened by Valkey: the service is not started,
nothing in the directory is changed, and the error says how to reset it (`stack down --purge`,
then `stack up`) or keep it by converting it with the Redis release that wrote it (rewrite its
append-only file as plain commands with `CONFIG SET aof-use-rdb-preamble no` and
`BGREWRITEAOF`, stop it, and change the record as the message says). Hash-field expiry and
vector sets cannot be converted. A snapshot of Redis-written data is likewise refused by a
checkout that runs Valkey (`snapshot_incompatible`).

### Data from Stack 0.1

A checkout an older Stack ran may keep its preset data where the presets of the tool Stack 0.1
used created it, in that tool's state directory, not under `$STACK_STATE_DIR`. Stack 0.2 still
finds that data (through its own data record, the session's
record, or that tool's state for the checkout's path), but treats it as read-only: it never
starts a service on it, writes into it, moves it or removes it.

- `stack up` refuses a service whose data is only there (`start_failed`). The message names the
  old directory and where Stack keeps data now, and the hint is the command that moves it:
  `mkdir -p <parent> && mv <old> <new>` (or `rmdir <new> && mv <old> <new>` when Stack already
  made an empty directory there). Run it, then `stack up` again. To start with empty data
  instead, move the old directory away or delete it.
- `snapshot restore` and `up --from-snapshot` refuse to replace such a directory, with the same
  hint.
- `down --purge` and `gc --reclaim-data` keep it and say so; delete it yourself when you no
  longer need it.

Stop the checkout's services before moving its data. Services Stack 0.1.24 to 0.1.28
started can be stopped with this Stack's `stack down`.

### Postgres templates

`initdb` takes about half a second per new database, more when several checkouts start at
once. Stack runs it once for each Postgres release, locale and time zone and keeps the result
as a template in `$STACK_STATE_DIR/templates/postgres/<key>/` (about 40 MB each); a new data
directory is a copy of it, made in milliseconds. On APFS, Btrfs and XFS the copy shares the
template's blocks until either is written, so a new database takes almost no space at first
(`stack ps` still counts each one in full). On macOS a data directory on another volume than
Stack's state directory, or on a filesystem that cannot clone, is made by `initdb` as before.
On Linux, when the filesystem cannot share a file's blocks, Stack keeps sparse regions
where possible and compares the entire copy with the template byte for byte, including
those regions. If the comparison fails, Stack discards the copy and runs
`initdb` for that database.

- `stack install` builds the template ahead of time; otherwise the first start that needs it
  does, and checkouts starting at the same time wait for that one build instead of each running
  `initdb`. Reinstalling or upgrading the release,
  changing a file it installs, the locale or the time zone, or (on Linux) the system C
  library, keys another template.
- A copy is the cluster `initdb` would have made, with its own system identifier and
  authentication nonce: Postgres stamps each cluster with a random identifier, which
  replication, `pg_rewind`, WAL archives and backup tools use to tell clusters apart, so Stack
  gives each copy a new one. It does this only for Postgres releases whose file layout it has
  checked (17 and 18); for others every new database is made by `initdb`. A template build it
  cannot do this for (a damaged control file, say) is never used or kept, and the database is
  made by `initdb` instead. A published template it cannot do this for is never used either:
  each new database that copies it first tries to remove it, waiting up to 5 seconds for the
  template's lock, and the service's log says what came of that (removed, or not and why).
  File times and the time of the cluster's first checkpoint come from when the template was
  built.
- A template is kept only when `initdb` was not held back by the machine (on a machine short of
  shared memory it lowers `max_connections`): such a build is used for that one database and
  the next new database tries again. A template is flushed to stable storage before it is
  used; one that could not be is used only until the machine restarts.
- Stack never runs a server on a template, and checks after every copy that nothing changed it
  since it was built; one that changed is never used, `initdb` runs instead, and Stack tries to
  remove the template the same way. Anything else that goes wrong with a template, including
  a full disk where templates are kept, also makes the database by `initdb`; the service's log
  (`stack logs postgres`) says which way a database was made.
- `stack gc` removes templates whose release was reinstalled or removed, and ones unused for 14
  days; `stack gc --dry-run` lists the ones a pass would try to remove. Deleting the directory
  by hand is safe while no `stack up` is starting a new database: the next one builds what it
  needs.

## Errors

| Code | When |
|---|---|
| `init_invalid` | An init list names an unknown task, repeats one, or names a task whose `services` exclude the service; `--reinit` names a service without init tasks, or a task input is invalid or unmatched |
| `init_failed` | An init task exited non-zero or could not start. Services stay running; fix it and run `stack up` |
| `snapshot_not_found` | No snapshot of that name for this project; the hint lists the ones there are |
| `snapshot_exists` | `save` to a name in use; pick another, `rm` it, or `--force` |
| `snapshot_incompatible` | The snapshot's preset or major version differs from this checkout's |
| `snapshot_invalid` | Stack cannot read the snapshot's metadata, its format is unsupported, or its manifest or stored data failed verification |
| `snapshot_unsupported` | A service that is not a postgres or redis preset, or data holding links or special files |
| `snapshot_failed` | The supervisor reports no data directory, Stack has no record of it for this checkout, it is not the recorded directory or lacks this checkout's marker, or a service has no data yet (run `stack up`); or a restore failed and every service was put back (details list each as `unchanged` or `rolled_back`) |
| `restore_incomplete` | A restore could not put every service back, could not be recorded, or was interrupted and cannot be undone, or its copies could not be removed; details list each service (`manual_recovery` with `old_data`), its services stay stopped, and `up` and `restart` refuse until it is resolved |
| `stop_unconfirmed` | A service could not be confirmed stopped; nothing was copied |

[All docs](../README.md)
