# Command reference

| Command | Does |
|---|---|
| `stack init [--tool NAME[=VERSION]]... [--service NAME[=PRESET][@VERSION]]... [--detect]` | Write a starting `stack.toml` (never replaces one) |
| `stack compile [--update \| --locked] [--reassign-ports]` | Resolve bundles and versions, write `stack.lock`, assign ports |
| `stack inspect` | Show the composed stack without writing anything |
| `stack skill <tool> [--name N]` | Print a pinned tool's [agent skill](skills.md) |
| `stack install` | Install the locked tools and service binaries; start nothing |
| `stack up [--ttl 30m] [--owner-pid N \| ancestor:NAME] [--timeout D] [--reassign-ports] [--no-init \| --reinit S] [--from-snapshot NAME \| --prepared [--replace-stale]] [--label K=V]...` | Start services, verify them, run pending [init tasks](data.md), record a session |
| `stack status [--project[=PATH] \| --all] [--label K=V]...` | Verify every service now (exit 1 if any fails in a started checkout) and renew the lease; with a [fleet selection](#fleet-selections), of every matching checkout |
| `stack restart [service... \| --changed] [--timeout D]` | Restart services (those the session launched when none named) and verify again |
| `stack run [--clean-env] [--timeout D] [--up [--ttl D] [--prepared [--replace-stale]]] <task> [args]` | Run a `[tasks.<name>]` once the services it declares verify |
| `stack exec [--clean-env] [--require S \| --require-all] [--timeout D] [--secret KEY]... [--up [--ttl D]] [--install] -- <cmd>` | Run a command with the stack's tools and env |
| `stack secrets import <PATH\|->` | [Import a dotenv file](secrets.md#store-values) from disk or stdin |
| `stack secrets set NAME` | Read one value from a pipe or redirected stdin |
| `stack secrets list` | List stored names in sorted order |
| `stack secrets rm NAME` | Remove a key from the project's shared store |
| `stack logs [service...] [--tail N] [--since-start] [--since D] [--grep TEXT [-i]] [--follow \| --project[=PATH] \| --label K=V]` | Show services' recent output (default 100 lines each) |
| `stack env [--shell bash\|zsh\|fish]` | Print the environment `exec` would give a command, for `eval` |
| `stack hook direnv` | Print an `.envrc` snippet that loads `stack env` |
| `stack down [--purge] [--project[=PATH]] [--label K=V]...` | Stop services and confirm they are gone; the checkout's supervisor exits with them; `--purge` also removes their data |
| `stack renew [--ttl D]` | Renew this session's lease, or set its TTL |
| `stack snapshot save\|restore\|list\|rm [NAME]` | Save and restore service data, shared by every checkout of the project ([data](data.md)) |
| `stack gc [--reclaim-data] [--dry-run \| --watch [--interval 60s]]` | Reclaim expired sessions and what deleted checkouts left, machine-wide |
| `stack ps [--no-size] [--project[=PATH]] [--state S] [--label K=V]... [--worktrees]` | List every checkout Stack has records for on this machine (read-only), or those selected |
| `stack mv <old> <new>` | After moving a checkout, carry its session, ports, tokens and data to the new path |
| `stack publish <dir> oci:<registry>/<repo>:<tag> [--force]` | Publish a bundle to an [OCI registry](registries.md) |
| `stack setup` | Nothing to set up: says that Stack installs tools into its store when a command needs them |
| `stack setup --gc-agent [--print \| --remove] [--enable]` | Write a launchd agent or systemd user unit that runs `gc --watch` |
| `stack completions <bash\|zsh\|fish\|elvish\|powershell>` | Print a shell completion script |
| `stack doctor` | Check the machine, project and declared secrets, then verify installed tools and presets |
| `stack errors [--markdown]` | List every [error code](errors.md) with its meaning, default hint and whether a retry can succeed |
| `stack mcp [--profile core] [--scope DIR \| --allow-host-purge]` | Serve over stdio. `--scope DIR` restricts checkout selection and disables fleet and shared snapshot operations. `--profile core` offers the daily loop. `--allow-host-purge` lets an unscoped server purge checkouts selected by label. See [coding agents](agents.md) |

Some flags are accepted and ignored until Stack 0.3.0, where they are removed: `down
--keep-supervisor` and `--stop-supervisor`, `inspect --all-skills`, `gc --stop-orphans` and `setup
--force` (and the matching MCP arguments `stop_supervisor`, `all_skills` and `stop_orphans`).

Every command accepts `-C <dir>` (the project directory), `--json` (from a command that returns a result, one result object on one line of
stdout, or one per pass for `gc --watch`; the commands that print text still do; `stack mcp` speaks JSON-RPC instead; see [reading results](agents.md#reading-results)) and `--quiet` (`-q`).

**Finding the project.** Without `-C`, Stack uses the nearest `stack.toml` at or above the
working directory. It searches no higher than the Git worktree root (the directory holding
`.git`), or `$HOME` and then the filesystem root outside Git, so a parent checkout's
`stack.toml` is never picked up by mistake. If none is found, `manifest_missing` says where it
looked and suggests `stack init`, which then writes one in the working directory. With `-C`,
Stack uses exactly that directory and searches nothing.

**Progress.** On a terminal, `compile`, `install`, `up` and `restart` print each step to stderr
as it starts and ends (`stack: install ...`, `stack: install ok (41.2s)`). Nothing is printed
with `--json`, `--quiet`, or when stderr is not a terminal. `NO_COLOR` turns off the coloured
`ok`/`FAIL` markers.

## Exit codes

| Code | Means |
|---|---|
| 0 | Success |
| 1 | `status` found a service unhealthy in a started checkout (`ok: true, passed: false`) |
| 2 | Usage error: bad arguments or flag values (`usage`) |
| 70 | Any other Stack error (`ok: false`), or a result that could not be written to stdout (see below) |
| 124 | Stack's own deadline passed (`timed_out`) |
| 128 + N | Signal N cancelled Stack, or ended the command `exec` or `run` ran |
| any | `exec` and `run` exit with the command's own code |

A command run by `exec` or `run` can itself exit 1, 2, 70 or 124, so the exit code alone
cannot say who failed. With `--json`, `ok` and `passed` can: `ok: true, passed: false` is the
command's failure, `ok: false` is Stack's. Through 0.1.22, Stack's own errors exited 1.

**Text output.** If the reader of a pipe stops early, as with `stack ps | head -1`, Stack
stops printing silently and keeps the command's status. For other stdout errors, Stack
attempts one `error[io]` diagnostic on stderr. Commands whose result is the text itself
(such as `env`, `logs` or `completions`) then exit 70 if they otherwise succeeded. Losing
a summary of work such as `up` or `down` leaves its exit code intact. Help and version
output keep their usual behavior. Programs you run handle their own streams.
Stack's own diagnostics are best effort and [bounded](guarantees.md).

**Exit 70 without a result.** Where `--json` prints a result (not `--help`, `--version`,
`hook`, `completions` or `errors --markdown`, which print text, and not `stack mcp`, which
exchanges JSON-RPC messages whatever the flag), a result is **one line ending
in a newline, read together with the exit code**. The line is written straight to stdout, and
a write the system refuses with an error (a pipe whose reader closed, a full non-blocking pipe,
a descriptor not open for writing, a file at its size limit) is never reported as success. A
call that otherwise succeeded exits 70; one that already failed keeps its own code (124, the
command's, the error's). Stdout then holds nothing or an unterminated beginning of the line,
never the terminating newline, and Stack writes nothing more to it. The beginning can be every
byte of the object but the newline, and then parses as JSON: **discard a final line that does
not end in a newline**, whatever it parses to. Stack tries to say why on stderr (`error[io]:
cannot write the JSON result to stdout`), but that write is best effort and may be missing too.
This 70 carries no `ok: false` and no `error.code`, and it says nothing about the operation,
which ran before its result was written and **may already have taken effect** (services
started or stopped, a command run to completion). Read the state again (`stack status --json`)
before repeating a call that is not safe to repeat. `gc --watch --json` ends this way, without
another pass, when a pass's line cannot be written; the terminated lines before it stand.

Two cases the system does not report as a failed write, so Stack cannot either. A file size
limit (`ulimit -f`) with `SIGXFSZ` at its default and unblocked ends Stack by that signal at
the write, as it ends any program: the caller sees death by signal, no exit code, and a
cut-off line. Where the caller ignores or blocks `SIGXFSZ` the write fails with an error
instead, and the rule above holds: 70 for a call that otherwise succeeded, its own code for
one that failed. And a stdout closed
outright (`>&-`) is, by the time Stack runs, `/dev/null`: the write succeeds, as it does for
`>/dev/null`.

## Which command does what

`compile`, `install` and `up` overlap: each does everything the one before it does, then more.

| Command | Resolves versions | Installs | Starts | Verifies | Needs first |
|---|---|---|---|---|---|
| `compile` | New or changed requests (`--update`: all; `--locked`: none). Writes `stack.lock` and ports | No | No | No | `stack.toml` |
| `install` | No: uses `stack.lock` (`lock_outdated` if stale) | Pinned tools and service binaries | No | No | Current `stack.lock` |
| `up` | No, like `install` | Whatever is missing | Every service (keeps unchanged ones running) | Every service, waiting until ready | Current `stack.lock` |
| `restart` | No | No | Named services (those the session launched when none named) | Those and the others still running | A session from `up` with unchanged configuration |
| `run` | No | The task's missing pins | Only with `--up`: the services the task needs | Every service; those the task requires must pass | Current `stack.lock` |
| `exec` | No | Only with `--install` (else `tools_not_installed`) | Only with `--up` | Every service; unverified ones withheld, required ones refused | `install` or `up`, or `--install`/`--up` |
| `env` | No | No | No | Like `exec` | `install` or `up` |
| `status` | No | No | No | Every service, now | Nothing (reports `not started`, exit 0) |
| `down` | No | No | Stops every service | Confirms they are gone | Nothing |

In practice: `compile` after editing `stack.toml`, `up` to work, `install` to warm a cache or CI
image without starting anything.

## init

Writes `stack.toml` in the project directory with the tools and preset services you name, and
commented examples of a service of your own and a task. It never replaces an existing file
(`project_exists`) and writes nothing else: run `stack compile` next. A `stack.toml` link, even
one pointing nowhere, counts as an existing file and is never followed. The file appears whole
or not at all, and of several `init`s at once exactly one writes it; the others get
`project_exists`. A tool without a version is `latest`, pinned to an exact release at the first
compile. A request `compile` is certain to refuse, such as a misspelled tool, is written with a
warning that says why.

```sh
stack init --tool python=3.13 --tool uv --service postgres@17 --service cache=redis
```

`--detect` also adds what the directory's own files suggest, and lists each under `detected`
(`kind` `tool` or `service`, `name`, `value`, `source`) in the `--json` result:

| Files | Adds |
|---|---|
| `.python-version`, `pyproject.toml` (`requires-python`), `requirements.txt` | `python`: the version a version file names, or the `major.minor` a lower bound such as `>=3.12` names, else `latest` |
| `uv.lock`, or `[tool.uv]` in `pyproject.toml` | `uv` |
| `.nvmrc`, `.node-version`, `package.json` | `node` at a version file's number, otherwise the `engines.node` range when present |
| `package.json` with `packageManager` | the exact `pnpm` or `bun` release, including when the field ends in a Corepack hash |
| `pnpm-lock.yaml`; `bun.lock` or `bun.lockb` | `pnpm`; `bun` |
| `rust-toolchain.toml` (a numeric `channel`), `rust-toolchain`, `Cargo.toml` | `rust` |
| `go.mod` | `go`, at its `go` directive |
| `.mise.toml` (or `mise.toml`) `[tools]`, `.tool-versions` | each plain pin (not `system`, a template or a backend such as `npm:`) |
| `compose.yaml`, `compose.yml`, `docker-compose.yaml`, `docker-compose.yml` | a preset service for each `image:` of Postgres (and pgvector, PostGIS), Redis (and Valkey), CockroachDB, Mailpit, Meilisearch, NATS, Qdrant or SpiceDB, at the image tag's major version when it starts with one |
| `.env.example`, `.env.sample` | `postgres`, `redis` or `nats` for a `DATABASE_URL`, `REDIS_URL` or `NATS_URL` with that scheme. HTTP(S) values of `MAILPIT_URL`, `MEILI_URL` or `QDRANT_URL` suggest their corresponding presets |

A version file wins over a manifest, and a found version over none. `--tool` and `--service`
win over a detected entry of the same name, which is then not listed. Detection only reads
files at the top of the directory: it never runs project code, reads at most 256 KiB of a file
(a larger one counts as present, unread), and ignores a link that leads out of the directory.
Without `--detect` nothing is read and the result has no `detected` key.

Review `warnings` before compiling. For instance, a mise file can supply tool pins, but
its environment and tasks have to be ported separately. Stack lists the skipped names and
leaves the original file alone.

For Compose, `images` lists each literal service image it found, its proposed preset (or
`null`), any replacement server and known gaps in `unsupported`. A proposal describes the
image even if you override it. Detection reads simple service entries, without expanding
variables, following includes or importing containers. Check these common differences.

- The PostgreSQL preset uses the `postgres` database. It does not import `POSTGRES_DB`
  or include pgvector or PostGIS. For `pgvector/pgvector:0.8.1-pg17` the proposal is plain
  `postgres@17`. If you need vector support, keep a custom service with a PostgreSQL build
  that ships pgvector. Only then can `CREATE EXTENSION vector` enable it in a database.
- Choose `--service temporal` explicitly. Stack pins the Temporal CLI, whose version differs
  from a Temporal server image tag. A generic `SMTP_URL` alone never selects Mailpit.
- A requested PostgreSQL major must have a published build. Stack keeps the requested major
  and fails compilation if it cannot supply it. Check the available majors before changing it.
- The `redis` preset uses Valkey 8.1.x. Redis Stack modules and Redis 7.4 field expiry
  (`HEXPIRE`) are unavailable.

`stack compile` and `stack inspect` warn about conflicts with the resolved Node and package
manager versions or a detected preset. `stack doctor` fails those checks. Review unsupported
images separately, since Stack cannot check services it did not import.

## compile

Resolves bundles and version requests, records exact versions and [artifact
checksums](#artifact-checksums) in `stack.lock`, and assigns this checkout's ports. Writes
nothing if resolution fails (`resolve_failed`).

Stack checks the composed tools and preset versions before fetching releases. If several
requests fail that check, the CLI lists them together. JSON and MCP return one entry per
problem in `error.details`, under the code of the first that is not retryable, or of the
first when all are. After validation, Stack reports independent version lookup failures
together. A transport or integrity failure stops further lookups.

- A plain `compile` resolves only new or changed requests. `--update` re-resolves everything
  and reports what moved. `--locked` resolves nothing and fails with `lock_outdated` if
  `stack.lock` is missing or stale. `up`, `exec` and `status` behave like `--locked`.
- `--reassign-ports` gives this checkout new numbers for all unpinned ports.
- `system` and `path:` tools name no release: they are locked as such and nothing is verified.
  `ref:`, `prefix:` and backend-prefixed tools (`npm:...`) are refused; see
  [tools](bundles.md#tools).
- An older `stack.lock` (version 1 to 3, written by Stack 0.1) is migrated to version 4 in one
  write: bundle pins are kept, and so is each exact release the catalog still provides; a
  release it does not provide fails `resolve_failed` with a hint to run `compile --update`.
  `install`, `up`, `exec`, `run`, `status`, `inspect` and `compile --locked` refuse an older
  lock with `lock_outdated` until this compile has run; `down` still stops what an older Stack
  started.
- Any writing compile removes the files an older Stack generated for the tool it used to install
  with, under `.config/` (`conf.d/stack.toml`, its lock and `.gitignore`), but only regular files
  whose first line is Stack's header, then the directories that leaves empty, and says what it
  removed. Files you wrote are never touched; `inspect` removes nothing.
- Git bundle sources accept only `ref=` and `dir=`.
- With `python` pinned, the environment sets `UV_PYTHON` and `UV_PYTHON_PREFERENCE=only-system`,
  so `uv` uses the locked Python. Set either in `[env]` to choose otherwise.

## inspect

Shows the composed stack: tools, services, ports, tasks, where each value came from, and the
[agent skills](skills.md) of the pinned releases. Before the first `compile` it previews what
would be locked; afterwards it fails if `stack.toml` has drifted from `stack.lock`.

## skill

`stack skill <tool> [--name N]` prints the `SKILL.md` of one `available` skill that `inspect`
lists under `skills`, at the release `stack.lock` pins; `--json` returns the same object as MCP
`stack_skill`. See [reading a skill](skills.md#reading-a-skill).

## install

`up` without starting anything: it installs every pinned tool and service binary, checking
downloads against `stack.lock`. Use it to warm a checkout or a CI cache. `exec` needs the
pinned tools installed and fails with `tools_not_installed` otherwise, rather than run
whatever release `PATH` holds.

For each Postgres preset whose release Stack makes templates for, `install` then builds the
[Postgres template](data.md#postgres-templates) its first `up` would build, in the service's
own environment and working directory, so that start (and every worktree started with it)
clones one. A newly sealed release can be used immediately on filesystems with subsecond
timestamps. For other recent changes, `install` waits up to two seconds. If another start
or install is building the template, `install` skips it. The install step reports the outcome
under `postgres_template.<service>`: `status` `built` or `cached` (with the template's `dir`)
or `skipped` (with a `reason`); the human output prints one line per service. A build that
fails publishes nothing and is a warning (with the end of its error output) and `skipped`,
never a failure: the first `up` that makes the service's data directory tries again. So is one
that runs out of its 60 seconds, which is checked a last time just before the template is put
in place: a template complete and flushed by then may still be published as the time runs out
(and is `built`, a template like any other, which a start checks before cloning). One stopped from outside (`install` cancelled or killed) stops too; if
it ends before it could report, the warning says the outcome is unknown, since a build is
published by one rename that may have just happened, and that first `up` checks the template
or builds it. A signal that stops it stops `install` with `cancelled`: the `install` step is
still reported completed, with what it installed, and the interrupted warm is a failed
`postgres_template` step. If Stack cannot confirm the processes stopped, the entry
carries `cleanup` (as a setup's does) and a warning names the version probe or `initdb`
that may still be running. As root nothing is built.

A cached `install` still checks the installed files and runs `postgres --version` in the
service's environment and working directory. When the pinned server matches and the
template record is valid for that environment, Stack can report `cached` without starting
the template helper. Linux keeps the helper for wrapper scripts and servers using
`LD_PRELOAD` or `LD_AUDIT` so it can stop their workers if `install` dies. The first
`up` still checks the cluster when it clones it.

## up

Installs what is missing, starts every service, checks each one and records a session.
Running it again is safe: while the compiled configuration is unchanged, running services keep
running, so to load code you edited use `restart`. When it changed (anything but `[tasks]`),
the session's running services all [restart](guarantees.md). When every pinned release is already installed, the
install step is skipped and says so (`skipped` in its detail); a pin that is missing installs
as usual.

- **Leases.** `--ttl 30m` expires the session after 30 minutes without use (`exec`, `run`,
  `status` and `renew` extend it). `--owner-pid N` ties it to a process that lives as long as
  your work: that very process, by PID, start time and boot, so a later process given its PID
  does not keep the session. `--owner-pid ancestor:<name>` finds that process for you: Stack walks up from its
  own parent and uses the nearest ancestor whose command name (or `argv[0]`) is `<name>`, for
  example `ancestor:claude` from a hook Claude Code runs. With no match it fails with
  `owner_not_found`, listing the ancestors it saw, and starts nothing. With neither flag, a
  project's `[session] default_ttl` (in `stack.toml`, e.g. `default_ttl = "30m"`) is the TTL;
  without that, the session lives until `stack down`. See [leases](#leases).
- **Timeout.** The default is 10 minutes, including downloads, installs and readiness.
  Stack checks the deadline before each group of services in dependency order and again
  after preparing the group's start request, just before publishing it to the supervisor.
  Once Stack sees that time has run out, it starts no new group and discards any unpublished
  request. The supervisor can still finish a request already published.
  On expiry you get `timed_out` (exit 124). If the start step times out before Stack
  requests every service, `error.details[0].cause.details[].not_started` lists those it
  skipped. They may already be running from a previous call. Check `status`, retry `up`,
  or run `down` before fixing a service that will never become ready. For services this
  call requested, the hint names a failing `ready_cmd` and its answer (`web's ready_cmd
  exits 7 (curl: (7) Failed to connect …)`). The `readiness` details keep the exit status
  and last output lines, including on a failed `restart`.
- **Port conflicts.** Use the same `STACK_STATE_DIR` across your checkouts on one host.
  Separate registries can reserve the same port between `compile` and `up`.
  If another program is already listening when `up` checks a port, `port_conflict`
  names the port and, where possible, the program. Stack leaves both the program
  and the assignment alone. `up --reassign-ports` moves only the conflicting ports
  and retries once. The result lists each move under `reassigned_ports` (`service`,
  `old`, `new`). For a preset's additional ports, `service` includes the role in both
  the error and the result. For example, moving `queue.monitor` leaves the NATS
  client port unchanged, even if the project pins it. If a pinned port itself
  conflicts, change the pin in `stack.toml` or free the port before retrying.
  To replace every unpinned port, run `stack compile --reassign-ports` and then `up`.
- **Other checkouts.** `up` first reclaims expired sessions and those of deleted checkouts,
  machine-wide, but never waits for another checkout: a session another command holds locked
  (a long `up` in another worktree, say) is skipped and listed under the `gc` step's
  `skipped`. A problem reclaiming someone else's session never fails `up`: the `gc` step
  becomes a `warning` and the message is added to `warnings`.
- **Postgres encoding.** A new Postgres cluster is created `UTF8` with locale `C.UTF-8`
  (code-point collation), whatever locale the shell running `up` has, so CI, `env -i` and
  containers get the same database as a laptop. A locale set in the project's `[env]` reaches
  Postgres too and takes precedence. An existing cluster keeps the encoding it was created
  with; when it is not `UTF8` (one created under `LC_ALL=C` by Stack 0.1.22 or earlier), `up`
  says so in `warnings`, with the commands to dump it and recreate it. Its data is never
  reinitialized. Redis likewise runs with `LC_ALL=C`, so a caller's locale the machine lacks
  (`LANG=en_US.UTF-8` in a minimal Linux image) cannot keep it from starting.
- **Recreated checkouts** start with empty data. If a checkout at the same path was deleted
  without `down`, its databases are moved to `<data dir>.replaced-<time>` (never deleted) and
  a warning names them. A service's data directory is under Stack's state directory
  (`$STACK_STATE_DIR/data/<checkout key>/<service>`); `.stack/session.json` names it, and [`gc`](#gc) reports and reclaims a deleted checkout's. The same checkout keeps its data across `down` and `up`.
- **Result.** `--json` gives one check per service (port, readiness, identity) and the
  session's id and lease. The full record, with PIDs and data directories, is
  `.stack/session.json`.
- **Failures** after the steps begin end with a progress record, `{steps, retry_safe,
  changed}`, saying what was done and whether a retry is safe. Service output in an error is
  cut to each service's last lines; `stack logs <service>` has the rest.
- **Init tasks.** Ordinary `up` verifies every service, runs pending `init` tasks and reports
  them in its steps and under `init`. If a task fails, `up` returns `init_failed` and leaves
  services running. The next `up` resumes from the failure.
  `--no-init` skips these tasks. `--reinit <service>` runs a service's list again. See
  [service data](data.md).
- **Snapshots.** `--from-snapshot <name>` fills each data directory that does not exist yet from
  a snapshot before the first start. See [service data](data.md#snapshots).
- **Prepared databases.** `--prepared` automatically reuses or builds a snapshot in fresh
  checkouts. On a build it starts applications after copying the databases.
  It requires declared init inputs and conflicts with `--from-snapshot`,
  `--no-init` and `--reinit`. Stale covered init gives `init_stale`. To keep local data,
  run `stack up --reinit <service>`. Adding `--replace-stale` to `--prepared` discards
  local rows in **all prepared databases of this checkout** only if a covered init is stale.
  See [prepared databases](data.md#prepared-databases).
- **Data from Stack 0.1.** Preset data an older Stack kept in the state directory of the tool it
  used to run services with is never written, moved or removed. When a service has no data where
  Stack keeps it now but has some there, `up` refuses to start it (`start_failed`), naming both
  directories, and the hint gives the `mv` that moves the data where Stack keeps it. Move it, or
  move it away to start empty, then run `up` again. `snapshot restore`, `up --from-snapshot`,
  `down --purge` and `gc --reclaim-data` likewise leave such a directory alone. See [data from
  Stack 0.1](data.md#data-from-stack-01).
- **Redis data.** The `redis` preset runs Valkey 8 (see [services](bundles.md#services)). Data
  that Redis wrote under an older Stack is not opened: `up` refuses to start the service, leaves
  the data exactly as it was, and says how to reset it (`stack down --purge`, then `stack up`) or
  convert it with the Redis release that wrote it.

## status

Checks every service now, not from a saved record: the process is alive, its port answers,
and, for Postgres, Redis and services with an [identity probe](identity-probes.md), that it is
this checkout's instance. `ok` stays true; `healthy` says whether everything passed, and the
exit code is 1 when it did not, unless nothing of the checkout is started (below). A session whose lease expired is not healthy either, though
its services still answer: `lease_expired` says why, and that the next `gc` or `up` stops them
(`stack renew` or any `exec` renews a TTL lease). When a service declares init tasks, `init`
gives each service's state (`done`, `pending`, `failed`, `stale` or `none`; see
[service data](data.md)).

**Not started.** A checkout with nothing of it started is not a failed check. `status` says so
only when it has looked, with the same evidence `down` confirms a stop with: no session, no
service process the supervisor reports, no command Stack started for it still running, a
command registry that can be read, and then (only in that case, so a checkout with a session
never pays for it) its supervisor's record read in full, whatever the manifest calls its
services now, and every process searched for the checkout's service token and command mark. In
practice that is a checkout that never ran `up`, or one stopped by a confirmed `down` (`down`
removes the session, so the two look the same). `status` then prints ``not started; run `stack
up` ``, exits 0, and reports `started: false` and `passed: true`. `healthy` is false (no
service was verified), except in a checkout that declares no services, where it is true as it
always was. The plain output still shows what is more than "not started": a service whose port
another program holds (with how to reassign it), init state, which outlives a session, and
warnings.

When any of that is there, `started` is true and a service that does not verify exits 1 as
before, with or without a session. Registered commands appear under `commands`; what the second
look turns up appears under `found`, and the plain output prints each as a `found` line: that
the last `stack down` here was not confirmed (see [below](#commands-still-running)), a process
carrying the checkout's environment (such as a helper a command left running), a service still running under
the checkout's supervisor, or why it could not look (a record that cannot be read).

The second look is best effort, like `down`'s own search. A process whose environment the
system hides from the start (on macOS, Apple's binaries such as `/bin/sleep`) and that `down`
never reported is seen by neither. The search reads each process once, so a handoff can slip
through it: a detached parent that exits after the process list was taken, leaving a new child
that was not in the list.

A supervisor record at this path may belong to another checkout: one that was moved away, or a
directory that was here before this one (another token). It does not make this checkout
started: `status` lists what it still runs under `other_checkout` (plain output: `other` lines)
and stays not started, exit 0. `stack up` here stops those services before starting this
checkout's own (its `stop_previous` step), and `stack down` here stops them too.

So the exit code of `status` alone does not say the services are up: to assert that, check
`data.started and data.healthy` with `--json`, or let the command that needs them say so with
`stack exec --require-all` (refused with `service_unavailable` otherwise), or start them first
with `--up`.

`commands` lists the commands Stack registered for this checkout (`exec`, `run`, MCP calls)
that are still running, also once the session is gone, from the [command
registry](#commands-still-running) alone. What a command left running after it ended is found
by `down`, and by `status` only in a checkout with nothing else started (see `found` above).
Each has the fields `down` reports. They do not make the checkout unhealthy, but one running makes it `started` (so not
"not started"); `down` is not confirmed while one runs.

Checking counts as using the session: `status` renews a lease that has not expired yet, like
`exec`. An expired lease is reported, not revived, and so is the lease of a session that is
stale or did not finish starting. The result carries a [`lease`](#leases) object.

### Endpoints

A verified service lists public connection variables under `endpoints` in
`status`, `up` and `restart`.

| Service | Connection variables |
|---|---|
| Postgres | `DATABASE_URL`, `PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE` |
| Redis | `REDIS_URL` |
| CockroachDB | `COCKROACH_URL`, `COCKROACH_HOST`, `CRDB_HTTP_PORT` |
| Mailpit | `SMTP_URL`, `SMTP_HOST`, `SMTP_PORT` for sending mail. `MAILPIT_URL` and `MAILPIT_HTTP_PORT` for the UI and API |
| Meilisearch | `MEILI_URL`, `MEILI_HTTP_ADDR` (`host:port`), `MEILI_PORT` |
| NATS | `NATS_URL`, `NATS_MONITOR_PORT`, `NATS_MONITORING_URL` |
| Qdrant | `QDRANT_URL`, `QDRANT_PORT` for HTTP and `QDRANT_GRPC_PORT` for gRPC |
| SpiceDB | `SPICEDB_ENDPOINT`, `SPICEDB_HTTP_PORT`, `SPICEDB_METRICS_PORT` |
| Temporal | `TEMPORAL_ADDRESS` (`host:port` for gRPC), `TEMPORAL_HTTP_URL`, `TEMPORAL_HTTP_PORT`, `TEMPORAL_UI_URL`, `TEMPORAL_UI_PORT`, `TEMPORAL_METRICS_PORT` |
| Custom | `<NAME>_URL`, `<NAME>_PORT` |

A project's `[env]` override appears only when it selects the local listener reserved for
that variable. Stack matches `SMTP_HOST` and `SMTP_PORT` together, independently of `SMTP_URL`.
An explicit external SMTP relay or web UI stays available when Mailpit stops. A local URL
that selects Mailpit's port is withheld even when the port has leading zeros.
Stack omits SpiceDB's preshared key and URL fragments and masks legacy passwords with `***`.

For [authenticated local endpoints](local-endpoints.md), Stack builds the public URLs
without password fields. Both `local_endpoints = "auth"` and `"uds"` require a password.
`uds: true` means TCP is disabled. The number selects the PostgreSQL socket and remains
reserved for Valkey. Use `stack exec --require postgres -- psql -X -w` with the generated
`PG*` environment. Use `redis-cli -s "$REDIS_SOCKET"` inside an authorized command for
Valkey on Unix sockets. It reads `REDISCLI_AUTH`. Keep private URLs out of arguments.
A service that fails verification lists its variables under `withheld` and has no `endpoints`.

Without `--json`, `up`, `restart` and `status` show each verified service's URLs and addresses
(including `TEMPORAL_ADDRESS`), with the same masking. Services with no such variables show
every endpoint. A service without an assigned port shows `port -`. A service that fails
verification shows its reason and the variables withheld from commands.

### Reason codes

A service that is not ready has a `reason` for people and a `reason_code` to branch on:

| `reason_code` | Means | Do |
|---|---|---|
| `not_launched` | Nothing in this checkout started it | `up` |
| `launch_incomplete` | The last `up` did not finish verifying it | `up` |
| `config_changed` | The compiled configuration changed since `up` | `up` |
| `process_changed` | Its process differs from the one `up` verified | `up` |
| `no_port` | No port assigned | `compile`, then `up` |
| `no_token` | No instance token assigned for its identity probe | `compile`, then `up` |
| `not_started` | The supervisor does not know it | `up` |
| `not_running` | The supervisor reports it stopped, failed or still starting | `logs`, then `restart` |
| `process_dead` | Its process is gone | `restart` |
| `wrong_port` | It runs on a port other than this checkout's | `down`, then `up` |
| `port_closed` | Its port does not accept connections | `logs`, then `restart` |
| `env_missing` | A connection variable it needs is not set | `compile`, then `up` |
| `probe_failed` | The identity check could not run or gave no answer | `logs`; fix the probe or the service |
| `wrong_instance` | The app's settings reach a different instance | `down`, then `up` |

## snapshot

`save <name>` copies this checkout's postgres and redis data, `restore <name>` replaces it,
`list` and `rm <name>` manage them. Only the data directory `up` recorded for this checkout is
copied or replaced. Running services, and those that depend on them, are stopped for the copy,
then started and verified again. A restore replaces every snapshotted service's data or none;
a failure lists what each service holds (`unchanged`, `rolled_back`, or `manual_recovery`
with where its old data is, `restore_incomplete`). Snapshots are shared by every checkout of the same
repository. See [service data](data.md#snapshots).

## restart

Stops the named services (all the session launched when none are named), waits until they are
gone, starts them again and verifies them and the others still running, which keep running. The [startup deadline](#up)
applies here too, including time spent stopping services. Fails with `no_session`
before `up`, `session_stale` when the configuration changed since `up` or a service it would
restart has not verified since it was launched (run `up`), and
`session_busy` while commands are running in the session. `session_busy` (from `up` too)
lists each Stack process running a command (`details[].pid` and `command`), or a `setup` whose
Stack process was killed (`pid`, `null` when it was not recorded yet, and `started_by`; see
[commands still running](#commands-still-running)). `down` is not refused while commands run: it is
how you stop everything, and those commands lose their services.

`restart` also restarts every launched service that `depends_on` one it restarts, and starts
nothing else. A service it would restart that depends on one outside that set needs that service
running, verified and passing its readiness first: otherwise `restart` fails with
`dependency_not_ready`, naming it and why, before anything is stopped, set up or started. A
`ready_cmd` that cannot be run (no `sh` on the stack's `PATH`, say) has not passed: the error
says why it could not run.
`stack restart <that service>` restarts it with what depends on it; `stack up` starts every
service that is not running.

A service can list `watch = ["app.py", "src"]`. When one of those files changes after the
service started, `status`, `exec` and `run` report it with a `stack restart` hint. Nothing
restarts automatically: `stack restart --changed` restarts the services whose watched files
changed and the launched ones that depend on them (none, when nothing changed), so an agent need
not pick the names out itself.

## exec

Runs a command with the stack's tools and environment. It runs in the directory you called
Stack from when the project was found by searching upward, and in the project directory when
you pass `-C`. `STACK_PROJECT` always names the project directory, and `STACK_COMMAND_MARK`
marks the command as this checkout's (see [`down`](#commands-still-running)); `stack env` sets
neither mark, and `[env]` cannot set it.

When the command receives [managed endpoint passwords](local-endpoints.md), Stack
filters them from stdout and stderr even in plain mode. Both outputs then use pipes.
Programs that check for a terminal may disable prompts or buffer their output.

- Services that do not verify keep their variables, but with the host replaced by
  `unverified.stack.invalid`, so an app that falls back to `localhost` fails loudly instead of
  reaching another server. `--require <service>` or `--require-all` refuses to run instead
  (`service_unavailable`). Repeat `--require` for several services (`--require postgres
  --require redis`); `--require postgres,redis` names one service called `postgres,redis`.
- `--timeout` starts when planning begins. Planning, spawn and macOS helper setup all spend the same
  budget. Stack checks the deadline again just before launch, including with `--json` and
  over MCP. If it has run out, including while a warning waited on a blocked stderr, the
  requested command does not start. Stack reports `timed_out` ("nothing ran", CLI exit 124),
  though preparation such as `--up` or `--install` may already have run. Once launch begins,
  the synchronous spawn and macOS helper handshake can finish after the deadline. The
  first wait check then ends the command unless it has already exited, in which case its
  own exit status wins. The command starts in a session of its own with stdin set to `/dev/null` and no
  controlling terminal (opening `/dev/tty` returns `ENXIO`). Inherited stdout and stderr can
  still be TTYs unless Stack filters managed passwords. When the deadline expires, Stack kills the command's primary group and sweeps
  visible live processes and thread groups still in its session, whatever process group they
  moved to (a command, or anything it starts, can move to a group of its own), and exits 124 (`timed_out`). For captured timeouts
  after command start (`--json` and MCP), `error.details[0].cleanup` reports the cleanup status
  (`confirmed`, `unverifiable`, or `still_running`); plain CLI writes the diagnostic to stderr
  best effort, and a closed stderr does not change exit 124 or the command's own exit code.
  When cleanup cannot be confirmed (for example an unsupported kernel, restricted `/proc` or
  seccomp, an unavailable macOS helper, or another user's process), Stack says so instead of
  confirming session cleanup; see [guarantees](guarantees.md). What completed `setsid`
  before targeting to outlive the command (a daemon, a `stack up` service) is left running.
- Several `exec` calls in one checkout plan at the same time, so a test runner that fans out
  does not queue behind itself. `up`, `restart`, `down`, `compile` and `gc` still run alone:
  they wait for commands that are being planned, and new ones wait for them. `run`, and `exec`
  with `--up` or `--install` while it starts or installs, run alone too.
- With `--json`, at most 64 KiB of each output stream is captured into the result (the end is
  kept; `stdout_truncated`, `stderr_truncated`, `stdout_bytes` and `stderr_bytes` say what was
  dropped), and Stack exits with the wrapper's observed exit code (a missing wait status or reap
  failure after start fails as `exec_failed` rather than returning a success envelope). Captured
  commands (`--json`, even without `--timeout`, and MCP) also run in a session of their own with
  stdin `/dev/null` and no controlling terminal (`/dev/tty` returns `ENXIO`); plain interactive
  `stack exec` and `stack run` without `--timeout` or `--json` keep the terminal's foreground
  group and `/dev/tty`. A command a signal ended has `exit_code: null` and `signal: <number>`,
  and Stack exits 128 plus the signal, with or without `--json`.
- **Cancelling.** SIGINT, SIGTERM or SIGHUP sent to Stack (unless inherited as ignored, which
  stays ignored) is passed on to the command, and Stack waits for it rather than exit and leave
  it running (an untimed plain command attached to a terminal is the exception, below). A 10-second grace begins when the waiter observes the first forwarded signal, and a
  second forwarded signal triggers cleanup at the next wait check; when either fires, the command
  is killed with its process group. For `--timeout`, `--json` and MCP calls, any forwarded
  interruption also sweeps remaining processes in secondary groups of the command's session —
  even if the wrapper exits promptly on the first signal — while leaving processes that
  completed `setsid` before targeting running; if cleanup after an interruption is not
  confirmed, `--json` and MCP add `data.cleanup` to a returned result, or
  `error.details[0].cleanup` when the captured command fails after it started (`timed_out`,
  `exec_failed`), and plain CLI writes the diagnostic to stderr best effort. When a signal arrives while an eligible user command
  overlaps one of Stack's own non-passing provider commands (for example over MCP), Stack closes
  new admissions and waits for user commands to retire. A cooperative 17-second budget starts
  at first dispatch or when the exit path first sees a pending signal. It includes registry access
  and up to 500 ms for best-effort stderr diagnostics. Stack attempts a generic warning if the
  registry stays busy. The warning can be lost if time runs out or the writer cannot start.
  Scheduling delays, system calls and a final wait of up to 10 ms can delay exit beyond this
  budget. Stack terminates with that signal or
  exits `128 + signal` without a stdio flush if raising the default signal returns (for example as
  Linux PID 1). When only user commands are running over MCP, Stack lets their calls reply
  within the same 17-second budget and exits `128 + signal`. A blocked output stream can
  leave replies incomplete. Over MCP, `notifications/cancelled` sweeps the command's session when received
  before the retirement decision closes, produces no JSON-RPC response, and attempts a bounded
  best-effort stderr warning if cleanup was unconfirmed and deferred signal shutdown did not take
  ownership of that command's report (at most one cancelled-call stderr writer runs at a time;
  further warnings while it is occupied, or if its writer thread cannot start, are dropped and
  counted internally and are not shown in CLI or MCP results). Without a terminal (an agent or CI runner)
  an untimed plain command has its own process group, so each signal reaches its original
  process group, and whatever is left of that original group once it ends is killed. On a
  terminal an untimed plain command stays in the terminal's foreground group (so it can read the
  terminal and gets Ctrl-C and SIGHUP directly, while Stack takes its immediate default action on
  SIGINT or SIGHUP), and a SIGTERM sent to Stack alone is passed on to the command's leader
  process only, as is the kill after the grace or a second SIGTERM. `run` behaves the same. A SIGKILL cannot be passed on.
- `--secret KEY` (repeatable) grants one key from the built-in store or pinned fnox. See [secrets](secrets.md).
- `--up` runs `stack up` first when there is no session, or it is stale (the configuration
  changed), expired, incomplete or has a service that does not verify. ([`run --up`](#run)
  starts and checks only what its task needs.) It also runs pending
  init tasks and resumes failed ones. After `stack up --no-init`, omit `--up` to leave init
  pending. With or without `--up`, a required service with stale init produces a warning
  on stderr and in JSON `data.warnings`. Use `stack up --reinit <service>` to rerun init.
  The session keeps its lease (a TTL, or an owner still alive) unless `--ttl` gives
  it a new one. A session it starts without a lease to keep gets the project's `[session]
  default_ttl`, else 30 minutes, so a one-shot call never leaves services running forever. `up` gets what is left of `--timeout`, at most its usual 10 minutes. What it
  did is listed under `prepared` in the `--json` result (`step` `up`, with the `reason`), and
  on stderr otherwise; nothing appears when it did not run.
- `--install` installs pinned tools that are missing, as `stack install` would, instead of
  failing with `tools_not_installed`. It is listed under `prepared` too (`step` `install`,
  with the `missing` pins), only when it ran.

### Clean command environments

Use `stack exec --clean-env -- python -V` or `stack run --clean-env test` to drop ambient
variables such as cloud tokens, `SSH_AUTH_SOCK`, `FNOX_PROFILE` and libpq routing overrides.
To require this for the checkout, add the following to `stack.toml`.

```toml
[security]
clean_env = true
```

The default is ordinary inheritance. Clean mode keeps only `HOME`, `TMPDIR`, `USER`, `LOGNAME`,
`SHELL`, `TERM`, `COLORTERM`, `NO_COLOR`, `CI`, `LANG`, `LC_ALL`, `LC_CTYPE`, `LC_COLLATE`, `TZ`,
`XDG_CACHE_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CONFIG_HOME`, `STACK_STATE_DIR`,
`STACK_CACHE_DIR` and `STACK_DATA_DIR`. Other locale categories such as `LC_NUMERIC` are dropped.
Stack builds the normal `PATH` including the caller's search path and applies tool settings,
project `[env]`, verified endpoints, Stack's own variables and explicitly granted secrets.
Use a trusted `PATH` and home directory. A program can still read files and use the network.

Endpoint checks, client fallback and fnox resolution use the filtered environment before
the command runs. When `--up` needs to start services, it also filters setup, new service
processes, probes and init tasks. The filter also applies to PostgreSQL template warming
during `exec --install`. Existing processes keep their original environment.
The project setting applies to service startup and verification even outside `--up`.
Stack itself and its trusted Git, registry and artifact installation helpers still use the
operator's configuration and credentials. `stack env` describes a shell overlay and cannot
clear your shell. It checks endpoints with the shell's ambient settings.

## run

Runs a `[tasks.<name>]` itself, in the project root with the stack's environment, once the
services its `services` list requires verify: every service when the list is omitted, none when
it is `services = []`, and exactly the listed ones otherwise (a listed service's `depends_on` is
not added). When a required service does not verify, the task is refused with
`service_unavailable`, whose `details` name only the required services that failed, and nothing
is installed or run. Any other service that does not verify is withheld as `exec` withholds it:
its endpoints carry `unverified.stack.invalid`, it is listed in `STACK_UNVERIFIED` and under
`unverified`, and a warning names it on stderr. A service that verifies keeps its endpoints,
listed or not.

`--up` starts the services the task lists, those they depend on and those their init tasks list,
and runs only their init tasks. An init task with no `services` list requires every service, so
list the ones it uses to let `run --up` start fewer. It starts none for `services = []`, and all when the list is
omitted or with `--prepared`. A broken service or a taken port the task does not need does not
stop it. A later `run --up` or `up` adds the services it needs. While the configuration is
unchanged, services already running keep running, except those that depend on one it starts
again; when it changed, they restart too. Until everything runs, `status` reports the others as
`not_launched`, so `healthy` is false.

A task gets the secrets it declares, and installs any missing pinned tool before it starts. `unknown_task` lists the tasks the project defines. `--up` and `--ttl`
work as for [`exec`](#exec). With `--up`, add `--prepared` before the task name to
[reuse prepared data](data.md#prepared-databases) on startup. Ordinary runs warn about
stale init for required services. Prepared runs fail with `init_stale` before the task.
If init is stale, add `--replace-stale` only to discard local rows in
all prepared databases of this checkout.

A body whose first characters are `#!` is a script: Stack writes it to a private file under its
cache directory (`$STACK_CACHE_DIR`, else `$XDG_CACHE_HOME/stack`, else `~/.cache/stack`), runs it
with the task's arguments as its arguments, and removes it when the task ends. The kernel runs
that file, so a cache directory on a `noexec` mount stops every shebang task (`permission
denied`); point `STACK_CACHE_DIR` at a file system that allows executables.

Any other body, one line or many, runs as `sh -o errexit -c '<body>'`, so the first command that
fails stops it. `sh` is the first executable `sh` on the stack's PATH, a relative PATH entry being
found from the project root; with none, the task fails with `command_not_found` before it starts.
The task's arguments are added to the end of the body, each quoted as one word: with
`run = "pytest -q"`, `stack run test -k 'a or b'` runs `pytest -q -k 'a or b'`. They are not
positional parameters (`$1` and `"$@"` are empty), and since they are appended text, how they
parse depends on how the body ends:

- A body that ends in `;` (or `&&`, `|`) makes the first argument the next command:
  `run = "make build;"` with `stack run t clean` runs `clean` as a command.
- A trailing comment swallows them (`run = "pytest # fast"` drops every argument), a body ending
  in a heredoc's terminator puts them on that line (so it no longer ends the heredoc, and they
  become its text), a trailing backslash makes the space before the first one part of the last
  word, and an unmatched quote takes them into the quoted string.
- A body of many lines gets them on its last line only.

When a task must receive arbitrary input as its arguments, write it as a script that uses
`"$@"`:

```toml
[tasks.grep]
run = """
#!/bin/sh
exec rg --hidden "$@"
"""
```

Stack's options, global ones such as `--json` included, go before the task's name. Every
argument after the name is the task's: `stack run test --timeout 3` gives the task `--timeout 3`,
while `stack run --timeout 5m test` bounds the run. A `--` right after the name only separates
(`stack run test -- -x` gives the task `-x`); any later `--` is passed on.

With `--json`, `data.receipt` says which code, configuration and data the task ran with, and
whether services, configuration or code changed meanwhile; see
[run receipts](agents.md#run-receipts).

### Run slots

Set `STACK_RUN_SLOTS` to a number in the environment of your shell or agents to cap how many
tasks run at once on this machine, in all checkouts together. Further `run` and `stack_run`
calls wait for a slot, and get one in no particular order. It is off when unset, empty or `0`.

- **What waits.** Only `run` and `stack_run`, before they plan or start anything. `exec`, `up`
  and the services never wait. A run that a task starts itself uses that task's slot, so nested
  runs cannot block each other. That is told from its parent processes: a run started through
  something that is no child of the task, such as a terminal multiplexer, another MCP server or
  `stack_exec` (which sets `STACK_EXEC_OF` for this), waits like any other. As `up` never waits,
  a run in a service's setup does not either while the MCP server that starts it runs a task.
- **How long.** At most `--timeout` (over MCP `timeout`, 10 minutes by default), and without one
  until a slot is free. Then it fails with `timed_out` and nothing has run. A run that gets a slot
  still has its whole timeout, so it can take twice as long in all.
- **What is reported.** `data.waited_ms`, and in a timeout's `error.details[0].waited_ms`. A
  plain `run` says on stderr that it waits, and how long it did. What changes in the checkout
  during the wait is part of what runs, not a change in the [receipt](agents.md#run-receipts).
- **Which value.** The number of cores suits tasks that keep one core busy, and fewer suits
  tasks that start a worker per core or need much memory. A lower cap than the machine can bear
  only delays results. Use the same value everywhere: a run looks at its own setting only, and a
  task that never ends, such as a development server, keeps its slot; start those with `exec`.
- **Whose.** The cap belongs to the state directory, and each user of the machine has their own;
  runs with another `STACK_STATE_DIR` count apart. A slot is free as soon as the Stack process
  that held it ends, however it ends. If that process is killed and its task lives on, the task
  no longer counts.

### Tasks written for Stack 0.1

Stack 0.1 ran tasks through the tool it then installed with. Stack runs them itself, with these
differences:

- Every body without `#!` runs through `sh`, a one-line command such as `cargo build` included,
  so a task needs a `sh` on the stack's PATH (`command_not_found` otherwise). Put a shell on the
  stack's PATH, or start the body with a `#!` line naming an interpreter.
- An argument such as `{a,b}` reaches the task as written; it is never split by brace expansion.
- The old runner's own variables are not set; use `$STACK_PROJECT` for the checkout root. The
  old runner's `[task] $ <command>` lines are no longer printed on stderr; Stack still writes its
  own warnings and diagnostics there.
- Task bodies are not templates. A body containing `{{`, `{%` or `{#` anywhere fails
  `stack compile` with `manifest_invalid`, so that a body the old runner would have rewritten
  as a template never runs with a different meaning. That includes shell text such as
  `${#name}`: telling the two apart is not reliable. This check is temporary: it stays through
  0.2 and is removed in Stack 0.3.0.

  Use shell expansion instead: `{{ env.HOME }}` becomes `"$HOME"` and `{{ config_root }}`
  becomes `"$STACK_PROJECT"`. For a value's length, count its characters with `wc -m`, which
  counts in the active locale (`café` is 4 under a UTF-8 locale; under the `C` locale it counts
  bytes). Here, of `$name`; this works in any POSIX `sh`, bash and dash included:

  ```sh
  echo $(( $(printf '%s' "$name" | wc -m) ))
  ```

  To write a literal `{{`, `{%` or `{#` (a `docker --format` template, say), split it across
  quotes: `'{''{.Id}}'`. A bundle's `{{bundle_dir}}` is still expanded, before this check.
- A pinned tool that is missing when a task starts is installed first, and the body does not
  start when that fails: `stack run` exits 70 with Stack's error (`store_failed`, say), and
  `stack_run` returns `isError: true`.

## secrets

`stack secrets import .env` reads the file once. Linked worktrees of this project can then
use the keys without copying the file. `import -` and `set NAME` take non-terminal stdin.
`list` shows names and `rm NAME` affects every worktree sharing the store. Only these CLI
commands manage the store. Stack stores values in plaintext outside the repository.
See [secret grants](secrets.md) for location, modes, limits and fnox fallback.

## logs

In an authenticated session the supervisor filters the exact passwords granted to each
service from stdout and stderr before storing, splitting or truncating records. It writes
private logs, including rotations. An old cursor still reads filtered records after a
restart or `down`. Existing log contents from older sessions are unchanged.

Prints up to `--tail` lines (default 100, at most 10000) that the supervisor kept for a
service. With no service named, or several, it shows each one with lines prefixed
`<service> | `; with `--json` the result is `{services: {<name>: {lines, ...}}, errors}`, where
`errors` lists services whose output could not be read. One named service keeps the
single-service result. The supervisor redacts a service's literal [granted
values](secrets.md#redaction-in-captured-output) before writing its output to disk.

- `--since-start` keeps only the current process's output, which helps after a restart. The
  supervisor stamps each line with the millisecond it was read, so the cut is exact.
- `--since 10m` keeps only output from the last 10 minutes.
- `--grep TEXT` keeps lines containing `TEXT` (a plain substring, not a regex); `-i` ignores
  case. `--tail` then counts matching lines, out of the last 10000.
- `--follow` (`-f`) keeps printing new lines until Ctrl-C ends it, as it ends `tail -f`. Every
  second Stack reads what each log gained since the last read (and nothing else: no window is
  read again and nothing is compiled), so every line is printed once, repeated lines included;
  output a rotation or truncation took before it was read is said on stderr. Not with `--json`;
  use `--cursor` there.
- `--cursor CURSOR` (with `--json`; MCP `stack_logs` takes `cursor`) reads only what was written
  after the position a previous result gave. Every result carries `cursor` (one per service, and
  one for all of them in a several-service result); pass it back, or `""` to begin with the
  oldest output kept (the last lines are what a read without a cursor returns). A cursor read
  returns each line once, repeated lines included, adds `timestamps` (when the supervisor read
  each line, Unix milliseconds, 0 for a line it did not stamp), caps the lines per read at
  `--tail` (`more: true` says to read again), and reports `gap: "rotated"` or `gap: "truncated"`
  when output was lost between the cursor and what is kept. It compiles nothing and reads only
  the new bytes (at most 1 MiB per read). The cursor names the log file (device, inode, and the
  generation in the header line each file the supervisor makes begins with) and the byte offset
  after the last whole line read, with a check of that line, so a rotation is followed into the
  new file, and a new file that reuses the inode of one rotated away is never read from the old
  file's offset: the read reports `gap: "rotated"` and returns the oldest file kept from its
  start. Files written by an older Stack's supervisor have no header; there the check of the
  line before the offset tells a new file from the old one, except one holding the very same
  line at that offset, and a file shorter than the cursor is taken for one truncated. A cursor
  an older Stack gave (it begins `v1`) is still accepted, but cannot show its file is still
  kept: its first read returns the oldest file kept from its start with `gap: "rotated"`
  (lines already read may come again), and the cursor it gives back is a new one (`v2`).
  A line still being written is left for the next read, and so is one that the rest of a read's
  1 MiB cannot hold after a rotation (it comes whole, with its timestamp, on the next read). A
  cursor naming a service no project can have (a name with `/` or NUL, `.` or `..`) is a
  `usage` error. A cursor of several services reads those
  services, a service with no log yet included (its output appears once it has some); a service
  added to the project since needs a new cursor.

The output is read from `logs/<service>.log` in the checkout's supervisor directory (see
[worktrees](worktrees.md#services-and-the-supervisor)); no process is started for it. Each log is
rotated at 16 MiB, one older file kept; at most the last 1 MiB is read. Each line is one record,
stamped with the millisecond the supervisor read it; a line longer than 64 KiB is stored as
several records, and output that ends without a newline is completed with one. The supervisor
holds at most 1 MiB of each service's output it has not written yet: a service's output waits
for room for up to a second (its writes block meanwhile, as on a slow terminal), then is
dropped, and the log says so (`[stack] N line(s) of output (B bytes) dropped`); the supervisor's
own lines never wait. A write that fails part way is cut back off the file where the filesystem
allows; where it does not (or a crash cut a record), the cut record's line is ended before
anything else is written, so the dropped-output note is always a record of its own, and that cut
record is the only one not as it was read. Logs are read and written only as regular files of
the checkout's own `logs` directory: a symbolic link in a log's place, or in the directory's, is
an error, never followed.
`unknown_service` lists the project's services; `logs_failed` means the output could not be read
(or the service never started in this checkout).

## env

Prints the environment `stack exec` would give a command right now, as `export` lines for
`eval "$(stack env)"` (`--shell fish` for fish; the default follows `$SHELL`). It is planned
exactly like `exec`: pinned tools must be installed, every service is checked, and an
unverified service's connection variables are poisoned or unset just as `exec` does. It renews
a TTL lease as `exec` does, but records no command as running. A
comment, and a line on stderr, names each unverified service and what was withheld.
`--json` returns `{env, unset, withheld, skipped}`.

For [managed connections](local-endpoints.md), CLI JSON and MCP `stack_env` give
password-free URLs and include the managed password keys in `unset`. Shell output
loads the live passwords from private files when evaluated. Disable shell tracing
and treat the resulting environment as sensitive. Use `exec` for fresh verification.

A variable whose name a shell cannot export is left out (`skipped`).

The output is a snapshot. Unlike `exec`, which checks services every time, a shell keeps these
values after a service stops or another checkout takes its port. Re-run `stack env` after
`up`, `restart` or `down`. See [worktrees](worktrees.md#your-shell-and-direnv) for shell and
direnv setups.

`stack hook direnv` prints an `.envrc` snippet that runs `stack env` and reloads when
`stack.toml`, `stack.lock` or the session changes.

## down

Stops every service and returns once the processes are gone and their ports closed, and, to
confirm, that no command Stack started for the checkout still runs (see [commands still
running](#commands-still-running)). It works
in a checkout that never ran `up`, such as a fresh clone with only `stack.toml` and `stack.lock`,
and confirms nothing runs there. Another program listening on one of this checkout's ports is
reported under `conflicts` and left alone. A service process the supervisor started for this
checkout but lost track of (its environment carries the checkout's token) is stopped too,
listed with `"unrecorded": true`.

A session record that cannot be read (left empty by a machine crash, say) makes every other
command in the checkout fail `state_invalid`. `down` then stops what the checkout's supervisor
recorded, with the same checks, and removes the record once that is confirmed
(`removed_unreadable`). With no supervisor directory there is nothing to stop, and the record
is cleared when there is no supervisor record, no port reserved for this checkout, and no
process seen carrying its token (a process whose environment cannot be read is not seen); commands
Stack started are looked for as in every `down` (see below). `down` reports exactly that (`recovery_checked`, and a `checked:` line). Without the supervisor's own record of this checkout, or with one that does not
account for every service, it stops nothing, keeps everything and says so. A record that
changes while `down` runs is kept and named.

The checkout's supervisor (see [worktrees](worktrees.md#services-and-the-supervisor)) stops each
service's process group (Postgres with `SIGINT`, and `SIGQUIT` 9 seconds later; the rest with
`SIGTERM`; `SIGKILL` after 10 seconds) and exits; `supervisor` is then
`{"stopped": true, "state_dir": "<its directory>"}`. A supervisor that was killed is not needed: `down` stops what it left by the recorded pid, start
time and process group. A checkout without services gets no `supervisor` field.

The supervisor also stops readiness commands and waits for live children in their process
groups. If the supervisor exits before it can verify that a group stopped, `down` checks
again. A `stop_unconfirmed` error with a `probe_group` number means that check also failed.
Retry `stack down` when Stack can read the process table again. Group numbers can be reused,
so do not use the number to stop processes yourself.

A session started by Stack 0.1.23 or earlier ran its services under a supervisor this Stack no
longer runs, so `down` (like `up`, `restart`, `status`, `logs` and `snapshot restore`) refuses it with
`session_stale`: the details name each recorded process and whether it is alive, and the hint
says to stop them with the Stack release that started them (or end the processes), then gives
the `rm` that removes the record. Sessions started by Stack 0.1.24 to 0.1.28 are stopped as
usual.

### Commands still running

A command Stack started for this checkout (`exec`, `run`, an MCP `stack_exec` or `stack_run`
call, or a service's `setup` that `up` or `restart` was running) holds its environment:
`DATABASE_URL`, the ports, and so on. `down` stops the services whatever runs, but it
does not report the checkout confirmed gone while such a command still runs, and it never signals one. It fails `stop_unconfirmed` (exit 70, as when a service did not
stop), with the services stopped and the session removed. Each command is a detail with
`"kind": "command"`, so you can tell "wait for your command" from a service process that would
not stop (those details have no `kind`): its `pid`, `program` (the executable's name, never its
arguments), `started_by` (`exec`, `run <task>`, `mcp stack_exec`, `mcp stack_run <task>`,
`setup <service>`, or what Stack could tell of a process found by its environment),
`running_secs` (that process's own age) and `found_by` (`registry`, `mark`, `token` or `session`, below).
A process of another checkout holding this checkout's service token has `"another_checkout": true`. The hint names
the PIDs to wait for or stop, never an MCP server's or another checkout's (for those it says to
look at that checkout); then run `down` again. Every later `down` says the same
until they have exited, and `--purge` removes nothing meanwhile.

**What `status` learns from it.** A `down` that ends without confirming, for any reason, leaves
a marker for the checkout (`<state dir>/unconfirmed/`, keyed like the registry: when, and the
error); a `down` that confirms removes it. `status` reads it: in a checkout without a session,
the marker (or one that cannot be read) makes the checkout `started`, with a `found` line saying
the last `down` was not confirmed and to run `stack down` again, also when a registered command
already makes it started. So `status` never
says "not started" after an unconfirmed `down` until a `down` confirms, and it agrees with
`down`: once a later `down` confirms (what it reported exited, or that `down` can no longer
see it, a limit listed below), `status` is not started either. If the marker cannot be written,
the failing `down` says so in its message and in a detail with `"kind": "marker"`. If a `down`
that confirms cannot remove it, its result is still the confirmed one (with any purge), plus a
warning naming the marker's path in `warnings`: `status` keeps reporting the last `down` as
unconfirmed until the file is deleted. `up` reads it only to warn that what that `down` reported
may still run beside the services it starts; it does not clear it: a session then exists, which
`status` goes by, and the next `down` decides.

A `setup` that outlived the `up` or `restart` that ran it may still change the services' data. Until
it has ended, `up`, `restart`, `snapshot save` and `snapshot restore` fail `session_busy`, with its
`pid` and `started_by` in the details (after a `down`, `restart` fails `no_session` first). Only the
setup's own process is looked at: wait for what it started too before you run the command again.
`down` lists both, what the setup started only where it can be seen (see the command mark below).

How Stack knows:

- **The command registry.** Every command is registered before it starts and removed when it
  ends, in `<state dir>/commands/`, keyed by the checkout directory itself (device, inode and
  creation time), not its path: it exists without a session, outlives `down`, follows a
  checkout moved with [`stack mv`](#mv), and a directory recreated at the same path does not
  inherit it. An entry names the command's own process by PID and start time, so a PID that is
  later given to another process never counts. Commands register while they plan, under the
  lock `down` holds, so none can slip in between `down`'s look and its answer. `status` lists
  exactly these, under `commands`. The registry's lock file stays after its last command ended, so
  its checkout's mark stays known (nothing removes it: it records no path for `gc` to check). A
  registry that cannot be read makes `down` unconfirmed (a detail with `"kind": "registry"`),
  and that `down` then stops only the services' own recorded processes and groups, nothing
  else; `status` reports `commands_error`. One that cannot be written stops the command from
  running. If the command's process could not be recorded once it started (a full disk, say)
  and the Stack process that started it is gone, whether it runs cannot be known: `down` stays
  unconfirmed (`"kind": "registry"`, naming how and when it was started) and `status` lists the
  other commands beside a `commands_error`, until you check it no longer runs and run `stack
  down --forget-unrecorded` (MCP `forget_unrecorded`), which removes such entries alone, under
  the registry's lock.
- **The command mark.** Each command gets `STACK_COMMAND_MARK`, and what it starts inherits it,
  also a child that daemonizes into a process group or session of its own and outlives the
  command. `down` (not `status`) also searches every process's environment for it, repeating
  until two searches agree so a process that forks and exits meanwhile does not hide its child.
  Only an environment Stack can read is seen: not another user's process, nor, on macOS, an
  Apple binary's such as `/bin/sh` or `/bin/sleep`. So a `/bin/sleep` that `sh -c 'sleep 60 &'`
  leaves behind after the shell exits is not found, and neither is a process that cleared its
  environment.
- **The service token.** A command a service of this checkout started (a service that runs
  `stack exec`) carries the checkout's service token too. `down` never signals a process the
  registry shows to be a command, or the Stack process running one, of any checkout, nor one
  carrying this checkout's mark or the mark of a checkout whose registry exists here (any other
  mark value counts for nothing), and it reports every such process holding this checkout's
  token: `down` is not confirmed while one lives. Each `down` decides once per process and keeps
  to it, for stopping and reporting alike. A leftover service process whose process group holds
  such a process is not signalled as a group: every other member is signalled one by one, while
  still in that group, and `down` is not confirmed while any of them survives. A worker that joins
  the group meanwhile is signalled only while it is in it and while a process seen in the group
  at the start (or found in it since) still holds the group's number; once none does, the number
  may name another group, so what it lists is reported, never signalled. The first listing of a
  leftover's group follows the same rule: it counts only while that leftover is seen leading the
  group right before and right after it. Such a process, and a worker that left the group, is a detail with `"unproven": true` and a `reason`: Stack could not
  show it belongs to this checkout, so check what it is before stopping it yourself.
- **The session (older Stack).** A command an older Stack started is not registered: Stack knows
  only the PID of the Stack process running it, from the session. While that process runs, the
  first `down` reports it (`started_by: "older stack"`, `found_by: "session"`) and nothing it
  started, and its hint names no PID to stop (it may be an older MCP server). That `down`
  removes the session, so a later one no longer knows of it: wait for that call to finish, or
  restart that session under this Stack.

Only the `down` process itself is left out, when it is the command (`stack exec -- stack
down`, also before the Stack process running it has recorded its PID). A shell that runs `stack down` and carries on (`stack exec -- sh -c 'stack down
--purge; more'`) counts: that `down` is not confirmed and purges nothing. Another checkout's
commands are never counted. To end the commands yourself, signal the PIDs the hint names; ending
a `stack exec` with SIGTERM passes the signal on to its command (see [cancelling](#exec)).

What `down` cannot rule out, so a confirmed `down` does not promise:

- A process a command left running whose environment Stack cannot read (another user's; on
  macOS, Apple's own binaries such as `/bin/sh` and `/bin/sleep`) or that cleared its
  environment, once the command that started it has ended.
- A process forked after `down`'s last search of process environments (two agreeing searches
  make it unlikely, not impossible).
- What a command an older Stack started left running, and that command itself once the first
  `down` removed the session.
- A command a running service starts inside that service's own process group: it ends with the
  service when the supervisor stops the group. (Stack's own `exec` and `run`, run without a
  terminal, put their command in a group of its own.)
- On a filesystem without creation times, a directory recreated at the same path that is given
  the same inode is the same checkout to Stack, and inherits its registry.
- While the registry cannot be read, a leftover service process that no supervisor record
  names is left running (that `down` is unconfirmed anyway).

Service data is kept, so the next `up` finds the same databases. `down --purge` (MCP:
`"purge": true`) also removes it once every service is confirmed stopped, and releases the
checkout's port reservations and identity tokens (the next `up` assigns new ones). It removes
only the data directories `up` recorded for this very checkout, and only as [`gc
--reclaim-data`](#gc) removes a deleted checkout's: the directory `up` saw, reached with no
link on the way, its `.stack-checkout` marker naming this checkout, the recorded supervisor
confirming the service is not running and no process carrying the checkout's token. Anything
else is kept, `purge.data[].kept` is true with the reason in `outcome`, and `purge.complete` is
false; `down` itself still succeeds. That includes something other than the recorded directory
found in its place (a copy, say). What is kept stays recorded, so the next `down --purge`
reports it again. `down --purge` first finishes an interrupted [snapshot
restore](data.md#snapshots). Old data that restore replaced and Stack cannot remove is also
listed as kept, with its path in `dir`, but only this once: delete it by hand. Data Stack
never recorded, and data of an earlier directory at the same path (moved aside by `up` as
`.replaced-<time>`), is never removed.

## renew

Renews the session's lease. `--ttl 30m` sets its TTL (giving a session without a lease one,
and keeping an owner process if it has one); without it, a session that has no lease fails
with `no_lease`, whose hint says how to give it one.

## Leases

`status` and `up` report the lease as a `lease` object, the same one `ps` lists per checkout:

| Field | Meaning |
|---|---|
| `kind` | `ttl`, `owner_pid`, `ttl+owner_pid`, or `none` (no lease, or no session) |
| `ttl_secs` | The TTL, when there is one |
| `renewed_at` | When it was last renewed (Unix seconds; 0 without a lease) |
| `expires_at` | When a TTL lease runs out unless something renews it first (Unix seconds) |
| `owner_pid`, `owner_alive` | The owner process, and whether it is alive now (absent when that cannot be told) |
| `owner_identity` | `pid+start_time+boot`, or `pid` for a lease an earlier Stack recorded |
| `owner_unknown` | Why whether the owner runs cannot be told; the lease is kept meanwhile |
| `expired`, `expired_reason` | The lease ran out, and why; `gc` or the next `up` anywhere reclaims the session |

`status` keeps `lease_expired`, the reason with what to do about it, beside it.

An owner is the process the PID named when the lease was taken: `up` records its start time,
the boot it runs in and, on Linux, the PID namespace `up` saw it from. The lease runs out once
that process exits: no process has the PID, the PID now names a process with another start
time (a reused PID), or the machine restarted. When that cannot be told, the lease is kept, as
for a live owner (a TTL beside it still runs out): on Linux, when the PID namespace it was
recorded from is not this one or cannot be read (a container sharing `STACK_STATE_DIR` with
the host, say, where the PID names another process), and when a process has the PID but its
start time cannot be read, now or when the lease was taken. Whether any process has the PID is
asked of the kernel itself (`kill(pid, 0)`): another user's process counts as running though it
may not be signalled, and only no process at all, or a zombie, counts as exited. A probe that
fails otherwise (refused, an I/O error, a status that is hidden) is never taken for an exit: it
cannot be told, for a bare-PID lease too. A command that keeps the session's
lease (`exec --up`, `run --up`, `renew`) keeps its owner as recorded. A lease Stack 0.1.24 or
earlier recorded names its owner by PID alone (`owner_identity` `pid`): it stays alive while
any process has that PID, as before, until a command names an owner again.

Which lease a session gets, when the command starting it names none:

```toml
# stack.toml (project only; a bundle that sets it is bundle_invalid)
[session]
default_ttl = "30m"
```

| Started by | `--ttl` or `--owner-pid` given | Otherwise |
|---|---|---|
| `up` | That lease | `default_ttl`, else none (lives until `stack down`) |
| `exec --up`, `run --up` | `--ttl` replaces the lease | The session's own lease when it has one (a TTL, or an owner still alive), else `default_ttl`, else 30 minutes |

`default_ttl` takes a duration as `--ttl` does (`90s`, `30m`, `2h`, `1d`); anything else, or
zero, makes every command that reads `stack.toml` fail with `manifest_invalid`.

## gc

Stops sessions whose lease expired, by TTL or because the owner process exited. While a command
Stack started in the session still runs (`exec`, `run`, an MCP call), or cannot be shown to have
ended (see [commands still running](#commands-still-running)), no pass reclaims it, `up`'s in
another checkout included; one after the command ended does. For a checkout that was deleted, it drops the session
once its services are confirmed stopped. `--watch` repeats every `--interval` until stopped.
After `--max-passes`, the exit code is 70 if the last pass failed. Collection continues
even if a text summary cannot be printed. With `--json`, each pass produces one object
and the watch ends with 70 at once if its line cannot be written to stdout.
Stack runs nothing in the background on its own. For unattended cleanup, run
[`stack setup --gc-agent`](#doctor-and-setup), or run `gc --watch` under your own supervisor or
agent runner.

`gc` decides from each session's record which ones look expired or belong to a deleted
checkout, and locks only those. If another command holds one of them, `gc` waits for it. A
record it cannot read, the index's or the checkout's own copy, is reported (`gc_incomplete`,
reason `session record unreadable`, naming the checkout where Stack can tell) and nothing of
that checkout is stopped, reclaimed or released; the other checkouts are handled as usual.
`--dry-run` lists it under `unreadable` and plans nothing for it; `ps` shows it as
`unreadable`. Run `stack down` in it.

`--dry-run` reports what `gc` would do and changes nothing: no supervisor query, no record
touched, no data directory opened, and no lock waited for (it takes and releases each Postgres
template's lock without waiting, to list only what a pass would try to remove). Each entry under `would_reclaim` has the
`session`, `project`, `reason`, `action` (`stop` for an expired lease, `release_if_stopped`
for a deleted checkout) and the recorded `services` (`port`, `pid`, whether that pid is alive,
supervisor id). `busy` means a command was running in it, so `gc` would leave it alone.
`deleted_checkouts` lists what deleted checkouts left: the `ports` that would be released and
the recorded `data` directories, each with `action` `report` (kept and reported), or
`remove_if_safe` with `--reclaim-data` (removed only if the checks below pass).
`after_session` marks a checkout whose session record is still kept: the rest goes only once
its services are confirmed stopped. `templates` lists the Postgres templates (see
[service data](data.md#postgres-templates)) a pass would try to remove (a pass can still leave
one in place, if it cannot be renamed): `dir`, `reason` and `bytes`;
one a build holds is left out, as a pass would skip it.
`gc` removes them without listing them in its result.

Each pass also collects Stack's [store](install.md): an entry that no lock of a checkout still
on disk references, that no command has used for 14 days, and that no running command holds is
removed. While some checkout's directory cannot be checked or its `stack.lock` read, nothing is
removed. The result's `store` gives what was `removed` (`tool/version/entry`), how many entries
were `kept`, and any `warnings`; with `--dry-run` the same report says what would go.

A checkout counts as deleted only when that can be shown: its path is not found and the
deepest directory above it that is there is on the very mount the checkout was on. With its
session, port reservations, identity tokens, data records and supervisor, Stack records the
filesystem's device and the mount: that mount's root (the highest directory above the checkout
on it), which directory the root is (device, inode, and birth time where the filesystem keeps
one) and, on Linux, the kernel's mount id with the boot and mount namespace it was read in
(Linux mount ids are reused once a mount is gone; the unique id of Linux 6.8 and later is
compared where both sides have it). The directory above the missing path must be on a mount
rooted at the same place, at the same directory; on Linux it must also be the same mount, by
id in the same boot and mount namespace, and by the root's birth time otherwise (with no birth
time to go by, a checkout deleted across a restart stays `unavailable`). So a lookup refused for
permission or failing for I/O, a volume that is not mounted right now (its directory under
`/Volumes` gone, or its mount point left empty), a bind mount that is not mounted (on Linux,
even one of a directory of the same filesystem, whose mount point has the same device), or a
directory at the path on another filesystem, shows nothing: such a checkout is `unavailable`,
and nothing of it is stopped, reclaimed, released or removed, not even an expired lease's
services. The same holds for a checkout whose session recorded it as the root of its own mount
when another directory is at its path on another mount: that is what the mount point looks like
while it is not mounted, so it is `unavailable` rather than `replaced`. `gc` lists it
(`left_alone`, with `stopped` false since nothing was stopped, the reason after `checkout
unavailable:`) without failing (Stack 0.1.24 and earlier said `stopped: true` there),
`--dry-run` under `unavailable`, `ps` with directory `unavailable`, and `up`'s pass under
`skipped` (`"skipped": "unavailable"`). After a reboot gives a filesystem another device number
(removable or network volumes, btrfs subvolumes), a checkout deleted from it stays
`unavailable` rather than being taken for deleted; one still there is still recognised by its
inode and the birth time its session recorded (with none recorded, the same inode under another
device may be another volume mounted there: `unavailable`, and `up` does not adopt its session).
A root birth time recorded on one side only (recorded but unreadable now, or readable now but
never recorded) is not taken for the same mount either.

Two things update where a record says its checkout is. A command run in the checkout (`up`, any
compile of it, the supervisor started for it) adopts the path's records for the checkout there
now and records its mount; where the mount cannot be learned it keeps what was recorded, unless
the checkout is now on another filesystem. Everything else, `gc` and other checkouts' commands
included, only observes: it brings a record up to date only where what is at the path is shown
to be on the very mount recorded (the same mount seen again after a restart gets its new ids),
so the empty mount point a volume or bind mount that is not mounted leaves at a checkout's path,
or another volume mounted there, never replaces the mount recorded, and once that mount point is
gone too the checkout is still `unavailable`, never deleted.

Records an earlier Stack kept (0.1.24 and earlier) name no mount. While their checkout is there,
a command run in it records its mount; `gc` completes them by observation only where that cannot
pass a mount point off as the checkout: data records whose checkout token is the directory's at
the path, and, where every mount has a device of its own (macOS), records whose device is the one
there. Once the checkout is gone they decide nothing on their own: one with only a device is
deleted only where every mount has a device of its own (macOS), never on Linux, where an unmounted
bind mount of the same filesystem leaves the same behind; one with no device at all is never
shown deleted, whatever its parent directory holds. On Linux an earlier Stack's session whose
path holds another directory on the same filesystem is `unavailable` rather than `replaced`, for
the same reason. Such a checkout stays `unavailable`, its reason saying so. To let Stack reclaim
it, first make sure it is not a volume or bind mount that is merely not mounted (mounting it
again is all that takes: it is found as it was). If it was deleted, recreate the checkout at that
path (its `stack.toml` with it) and run `stack up` there: that adopts the path's records for the
new checkout and records its mount if there is no conflicting session. `stack down --purge`
there then releases its ports and identities, or deleting the directory lets `gc` reclaim them.
If `up` reports `session_conflict` and `gc` still reports `unavailable`, the old session needs
manual recovery. Confirm its services are stopped before changing its records. A directory
recreated at the path and left alone does not give `gc` evidence about the original checkout.

A deleted checkout that has no session left (it ran `down` before it was removed, or `gc`
confirmed its services stopped) gets its port reservations released at once, and its
supervisor directory (records and logs) removed. Its services' data, which Stack keeps under
its state directory (`$STACK_STATE_DIR/data/<checkout key>/<service>`), is
reported with its size and kept; `--reclaim-data` removes it. Data is removed only when all of these hold, otherwise it is kept and the result says why:

- `up` recorded that directory for that checkout, and its `.stack-checkout` marker still names
  it (data a later checkout at the path took over, or data Stack never recorded, is never touched),
- it is the very directory `up` saw while its service ran: found where it resolved then
  (aliases such as macOS's `/tmp` and `/var` resolved), with no link on the way and the same
  device and inode. A directory above it replaced by a link, even to the same place, or a copy
  put in its place marker and all, is left alone; it is removed through the directory checked,
  never by looking its path up again. Data recorded before its directory existed, if anything is there, is kept until
  an `up` sees it,
- the data directory and everything in it are on its parent's mount. Stack checks the whole
  tree before deleting anything. It keeps the data if a directory cannot be opened or listed,
  or a mount is present. On Linux this includes a bind mount of a single file. Stack reads
  mount IDs from `statx` or `/proc/self/fdinfo` on Linux and real filesystem IDs on macOS.
  It checks each directory again by name after listing it and before descending. It removes
  links themselves without following them. A mount detected during deletion stops the walk
  and leaves the record. Files removed earlier stay deleted. Avoid moving or mounting over
  a directory during cleanup. After its last check, Stack can still remove files from the
  original directory through its open handle,
- the supervisor recorded with it confirms the service is not running, and
- no process carrying the checkout's token runs.

A path that holds a directory again keeps everything: `up` moves the old data aside there (see
[recreated checkouts](#up)). Data an older Stack kept in the state directory of the tool it used
to run services with is never removed: the result says it was kept and where (see [data from
Stack 0.1](data.md#data-from-stack-01)); delete it by hand once you no longer need it.

A deleted checkout's services that Stack's own supervisor runs are stopped by `gc` through
their recorded pid, process start time and group (never another process that took the pid).
For services Stack 0.1.23 or earlier started under its retired supervisor, which this Stack
does not ask, `gc` cannot confirm that a deleted checkout's service stopped: it fails with
`gc_incomplete` and keeps the record. A live process comes with `recovery.inspect`, a command
that shows the recorded process, and sometimes `recovery.stop`. Run inspect first, stop only if
the PID still matches, then run `gc` again. The two steps are not atomic, which is why Stack
does not do this for you. (`gc --stop-orphans`, which once did, is accepted and ignored until
0.3.0.)

## ps

Lists every checkout this machine's Stack state has records of: a session, port reservations,
identity tokens or a data directory `up` recorded. For each: its path, whether the directory
still exists (`dir` is `present`, `missing`, `replaced`, or `unavailable` when that cannot be
shown: see [gc](#gc)), the session id and `state`, the
lease (see [leases](#leases)), and for each service its port, pid and
data directory, with the directory's size on disk. `state` is `running` (every service live),
`partial`, `stopped`, `launching`, `recorded` (a session without services) or `reserved`
(records but no session). `reclaimable` marks a checkout [`gc`](#gc) reclaims: its directory is
shown to be gone and no session of it is left, so gc releases its ports and reports its data, which
`--reclaim-data` removes where it is safe. `totals` adds it all up, with the data of reclaimable
checkouts in `reclaimable_bytes`.

For `uds: true`, `ps` checks only the PID. It reports `port_accepting: false` and
omits the TCP endpoint even when another process listens at that number.

The checks are liveness only, and the field names say so: `pid_alive` (a process with the
recorded pid exists) and `port_accepting` (something accepts connections on the port, which may
be another program). `ps` never checks identity; `stack status` in the checkout does. It takes
no lock, so it never waits behind a running `up`, and it needs no `stack.toml`. Measuring data
directories walks them, which can be slow for large databases: `--no-size` skips it
(`data_bytes` is then `null`).

Each checkout also says, where it can be read cheaply from files (no `git` is run per
checkout): `project_id` (one id for every worktree of a repository at the same subdirectory,
the identity [snapshots](data.md) share), `branch` and `head` (the 7-character commit) from its
Git directory, its session's `labels` (`up --label`), `commands` (commands Stack started there
still running, from the command registry), and `watch_changed` (live services whose `watch`
files in its `stack.toml` changed since they started: `stack restart --changed` restarts them).
A live service of a session gets an `endpoint`: its preset's connection URL
(`postgresql://postgres@127.0.0.1:<port>/postgres`, `redis://127.0.0.1:<port>`, ...) or
`http://127.0.0.1:<port>` for a custom service. Fields with nothing to say are left out.

Selections narrow the list (all must hold): `--project[=PATH]` lists the checkouts of the
project of the current checkout (or of `PATH`), `--state S` those in state `S`, and
`--label K=V` (repeatable) those whose session has every label given. `--worktrees` also lists
the repository's worktrees that have a `stack.toml` and nothing of Stack's recorded yet, as
state `unstarted` (one `git worktree list` for the repository). `totals` count what is listed.

## Fleet selections

`status`, `logs` and `down` act on one checkout unless given a selection: `--project[=PATH]`
(every checkout of the current checkout's project, or of `PATH`'s, with Stack records),
`--label K=V` (repeatable: checkouts whose session has every label), and for `status` also
`--all` (every checkout with records). Only checkouts whose directory is still there are acted
on, one after another, each under its own lock. Labels are set by `stack up --label K=V`, kept
while the session lives (a later `up --label` adds or replaces keys) and gone after `down`.
A path is given only as `--project=PATH`: `--project PATH` (with a space) is refused as a usage
error naming that spelling, in `ps` too, rather than taking the path for a service of `logs`.
`stack logs --project web` is still the `web` service of every checkout: for `logs`, only a word
with a `/`, or `.` or `..`, is taken for a misplaced path.

- `stack status --project` returns `{checkouts: [{path, branch, labels, status | error}],
  total, running, healthy, passed}` and exits 0 only when every started checkout is healthy and
  every status could be told (1 otherwise).
- `stack logs --label agent=claude` returns `{checkouts: [{path, branch, labels, logs | error}]}`;
  for people each line is prefixed `[<branch or directory>:<service>]`. Not with `--follow`.
- `stack down --project [--purge]` returns `{checkouts: [{path, branch, labels, down | error}],
  confirmed, failed}` and exits 1 when any checkout's stop failed or was not confirmed; one
  failing does not keep the others from stopping. Not with `--forget-unrecorded`.

## mv

When a checkout was moved or renamed (`git worktree move`, `mv`), its records still name the
old path, and Stack reports `session_conflict` in it. `stack mv <old> <new>` carries them over:
the session record, port reservations, identity tokens and the record of finished
[init](data.md#init-tasks), so the checkout keeps its ports and no database is initialised twice.
Relative paths resolve against the working directory. Service data is kept per checkout path,
so `mv` also moves each data directory `up` recorded for the checkout to where Stack keeps data
for the new path (`$STACK_STATE_DIR/data/<key of the new path>/<service>`). The
[checkout token](../DESIGN.md#runtime-contract) follows from the path, so each moved directory
gets the new token in its `.stack-checkout` marker and in Stack's data record, as `up` would
write them. The old path's supervisor directory (records and logs) is removed.

Data is checked as [`gc --reclaim-data`](#gc) checks it before removing anything: it must be
the very directory `up` recorded (where it resolved, no link on the way, the same device and
inode) and its marker must name the checkout. It is moved by renaming that directory, never
copied, so a new path on another file system is refused. Data recorded for an earlier
directory at the old path, or whose marker names another checkout, is left where it is (`gc`
reports it); data that is already gone is dropped from the record.

`mv` changes nothing unless everything checks out:

| Code | When |
|---|---|
| `mv_services_running` | Something recorded for the old path may still run: a live pid, an open port, a supervisor that still holds its lock or does not report a service stopped, an interrupted start, or a process carrying the checkout's token. Running services were started with the old path in their configuration, so only that path can stop them: move the directory back, run `stack -C <old> down`, move it again and rerun `stack mv` |
| `session_busy` | A service's `setup` still runs, or may, though its `up` is gone: wait until it and everything it started have ended, then rerun `stack mv`. If no process is named, check that it is gone, move the directory back and run `stack -C <old> down --forget-unrecorded` first |
| `mv_target_has_state` | The new path has a session of its own: run `stack -C <new> down`, or move elsewhere |
| `mv_source_exists` | The old path still exists, so nothing was moved. A copy needs no `mv`; it gets its own ports on `up` |
| `mv_nothing_recorded` | Nothing is recorded for the old path; `stack ps` lists what is |
| `mv_target_missing` | The new path is not an existing directory; move the checkout first |
| `mv_data_unmovable` | A recorded data directory cannot be confirmed to be the checkout's (replaced, linked, never seen by `up`, or named only by a session older than the data record), or its place at the new path already holds data |

Ports and tokens that a compile at the new path assigned (a worktree hook usually compiles
first) are replaced by the old ones, and the result's `notes` say so. A compile anywhere
releases the reservations of a path that no longer exists, so run `stack mv` before other
Stack commands to keep the old ports; the data moves either way.

## completions

`stack completions <shell>` prints a completion script for bash, zsh, fish, elvish or
PowerShell. For example:

```sh
stack completions zsh > "${fpath[1]}/_stack"
stack completions bash > ~/.local/share/bash-completion/completions/stack
stack completions fish > ~/.config/fish/completions/stack.fish
```

## doctor and setup

`doctor` checks that `git` and `tar` run, that the state directory is writable, and, inside
a project, that it compiles against `stack.lock` without writing anything (a lock that needs
`stack compile` is said in the `project` check, and an older lock version fails it with
`lock_outdated`). Each failing check has a `hint`, and without `--json` the failing ones are
listed first.

For tools and presets pinned for this machine, `doctor` compares each installed entry with
its manifest, including each file's SHA-256. An available release that hasn't been installed
yet passes with a reminder to run `stack install`. A damaged entry or a release with no
build for this machine fails the check. The `store` checks skip `system` and `path:` tools.
Stack checks [declared secrets](secrets.md#diagnosis) against the built-in store. When a
pinned fnox is needed, Stack verifies its installation and asks for a description of the
remaining keys without requesting values. These checks never download or repair a release.

The `stack` check names this release and binary, and warns when another `stack` comes first on
`PATH` (which hooks, agents and `stack mcp` registrations run) or when `stack.lock` was last
written by another release. `stack.lock` records that release as `written_by`; it is not part
of what the lock pins, so it never makes the lock outdated, and `compile` changes it only when
it rewrites the lock anyway (and otherwise warns when it differs).

The advisory `security` check observes Linux pidfds, the Landlock ABI, seccomp and user
namespaces, or the deprecated Seatbelt launcher on macOS. The check writes no files, runs
no subprocess, opens no network connection and creates no namespace or filter. It never
fails `doctor`. Its `ok: true` means the report ran. Stack applies no OS containment
(`stack_enforcing: false`).

In `--json`, each capability includes a `reason`, kernel or OS `support`, observed host
`policy` for this process and an overall `status`. A successful query is `available`, an
absent or denied feature is `unavailable`, an inconclusive probe is `unknown`, and one for
another OS is `not_applicable`. A positive namespace quota cannot establish permission to
create one. Finding `/usr/bin/sandbox-exec` does not establish permission to use it. Both
leave policy unknown. `enforcement` records `external` for an observed outer seccomp filter
or strict mode, `none` when no enforcement is observed or the feature is a process handle,
`unknown` when it cannot be determined, or `not_applicable`. Availability alone says
nothing about whether a checkout or service is protected.

The advisory `storage` check never fails. It checks whether this project's snapshot
store supports copy-on-write clones. Before the first `snapshot save`, it checks the
nearest existing parent of the store within `$STACK_STATE_DIR`, including the state
directory itself. The earlier `state_dir` check creates the state directory if needed
and checks write access. Stack holds that directory open so a replacement link cannot
redirect the probe outside it. A link to a store outside the state directory gives
`unknown`.

On Linux, Stack tries a reflink between two unnamed files. If the filesystem cannot
create unnamed files, the result is `unknown`. On macOS, Stack checks write access
and asks the volume whether it supports `clonefile`. Neither check creates named
scratch files. Individual snapshot files can still require a plain copy. Stack flags
recorded data directories for this checkout on a different volume (device) because
clones cannot cross volumes.

With `--json`, the check adds a `storage` object with `cow` (`yes`, `no` or `unknown` when
the check could not run), `clone` (`clonefile` or `reflink` when supported), `probed` (the
directory checked) and `cross_volume` (each flagged `service` and `data_dir`). Paths are
for display. Bytes that are not UTF-8 appear as the Unicode replacement character.

`setup` has nothing to set up: Stack installs tools into its store when a command needs them.
It prints that and exits 0 (`--json`: `{runtime: "native", installed: false, detail}`).
`--force` is accepted and ignored until 0.3.0.

`setup --gc-agent` writes a per-user service that runs `stack gc --watch`, and prints the
command that loads it. It loads nothing unless you add `--enable`.

| Platform | File | Load it with |
|---|---|---|
| macOS | `~/Library/LaunchAgents/dev.stack.gc.plist` (log: `~/Library/Logs/stack-gc.log`) | `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.stack.gc.plist` |
| Linux | `~/.config/systemd/user/stack-gc.service` (`$XDG_CONFIG_HOME` if set; log: the journal) | `systemctl --user daemon-reload && systemctl --user enable --now stack-gc.service` |

The service runs the `stack` on your `PATH` (else this executable) with your current `PATH`
and any of `STACK_STATE_DIR`, `STACK_CACHE_DIR`, `STACK_DATA_DIR`, `XDG_STATE_HOME`,
`XDG_DATA_HOME` and `XDG_CACHE_HOME` that are set, so it sees the same sessions and store you
do. A unit an older Stack wrote may carry other variables: run `stack setup --gc-agent` again to
replace it. Run it again after changing those. `--print` shows the file without
writing it. `--remove` deletes it and prints the unload command (`launchctl bootout
gui/$(id -u)/dev.stack.gc`, or `systemctl --user disable --now stack-gc.service`); with
`--enable` it runs that command first.

## Errors

Every code, with its meaning, default hint and whether a retry can succeed, is in [error
codes](errors.md). `stack errors` prints the same list. For syntax errors in `stack.toml` or
`bundle.toml`, Stack names the file, line and column and shows the line with a caret, unless
the line could hold a secret (an inline table, or a name such as `secrets` or `API_KEY`). It
reports up to eight unknown keys at once, and suggests the key, preset or catalog tool a
misspelled one resembles. An error about a service, tool, task or variable of `stack.toml`
has its `file`, `line` and `column` in `details`. For a
[name that breaks the bundle rules](bundles.md#names-in-a-bundle), Stack identifies the
source, file and field.

Upgrade Stack if a newer version wrote `stack.lock` (`lock_invalid`, without a `next` step).
If Stack 0.1 wrote the lock (version 1 to 3), run `stack compile` to update it
(`lock_outdated`).

## Artifact checksums

`stack.lock` (version 4) records, for every pinned tool and preset service on every listed
platform, exactly what Stack downloads: each artifact's URL, SHA-256 and size, how it unpacks,
and which directories go on `PATH`. A machine that installs a locked release gets exactly those
bytes, or the install fails naming the tool. Stack checks the size and digest of every download
before it unpacks a byte, then seals the unpacked entry in its store read-only. The checksum is
the one the upstream publishes where it publishes one (`checksum = "upstream"`); otherwise
Stack hashes the download itself when it locks (`checksum = "computed"`).

Temporal publishes `checksums.txt`. Mailpit, Meilisearch and Qdrant lack separate checksum
files, so the first compile and `compile --update` download each listed platform's build
to hash it. Meilisearch 1.60.1 alone totals about 1 GB for the three default platforms.
For local-only use, `platforms = ["current"]` limits the download to this machine's build.

```toml
# stack.toml, project only (a bundle cannot set it)
[lock]
platforms = ["macos-arm64", "linux-x64", "linux-arm64"]   # the default
artifacts = "best-effort"                                 # or "required"
```

`platforms` takes `macos-arm64`, `macos-x64`, `linux-x64` and `linux-arm64`, `linux-x64-musl`
and `linux-arm64-musl` for musl Linux, or `"current"` for the compiling machine. The lock is the
same whichever machine wrote it. `macos-x64` is left out by default because Stack's PostgreSQL
and Valkey builds do not cover it; a tools-only project can add it. Bun gets a `-baseline` entry
too on x64 Linux, for CPUs without AVX2.

A listed platform the upstream publishes no build for is recorded as a miss, so `compile` warns
once (`<tool> has no build for <platform>`) and never asks the network about it again for an
unchanged request. With `artifacts = "required"`, a miss on any listed platform fails `compile`
with `artifact_unlocked`. Whatever the policy, a machine whose own platform is a miss cannot
install that pin (`artifact_unlocked`), since Stack installs only verified builds: pin another
release, or use `system` or `path:` for that tool.

A committed checksum only changes under `compile --update`, which reports every change. An entry
already in the store is checked against its own manifest, not downloaded again.

| Code | When |
|---|---|
| `artifact_mismatch` | A download differs from `stack.lock`. Check upstream; if the change is expected, run `compile --update` and review the diff. `details` give the `url`, `tool`, `version` and the recorded `sha256` and `size`. Also a store entry changed since it was installed (`reason: store_corrupted`): remove it and install again |
| `artifact_unlocked` | A pin has no build for this machine, or `artifacts = "required"` and a pin has no build for a listed platform. Drop the platform, pin another release, or use `best-effort` |
| `lock_invalid` | `stack.lock` is malformed or inconsistent (a row that does not match what the catalog would lock for it); `compile --update` replaces it |
| `store_failed` | A download, unpack or store write failed (network, disk space, permissions); safe to retry |
| `store_refused` | An archive or its lock entry breaks a store rule (a path leaving the entry, two artifacts writing one file, a `bin` that is not a directory); nothing was installed |

[All docs](../README.md)
