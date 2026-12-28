# Design

Evidence for these decisions is in [eval/archive/REPORT.md](../eval/archive/REPORT.md), an evaluation
made with Stack 0.1.x; its findings and numbers have not been measured again for 0.2.0.

## What stack owns

| Layer | Owner |
|---|---|
| Resolving, downloading, verifying and installing tools | **stack** (its catalog and a machine-wide store) |
| Supervising service processes | **stack** (one supervisor process per checkout) |
| Bundle format, composition, conflict rules, files, distribution, locking | **stack** |
| Sessions: one record of a running instance, verified endpoints, ownership | **stack** |
| Agent interface: JSON, structured errors, refusing on stale state | **stack** |

Stack 0.1 installed tools through an external tool manager and, through 0.1.23, ran services
under an external supervisor. Since 0.2.0 Stack does both itself (`src/runtime/` and
`src/supervisor.rs`) and depends on no other tool at run time. A bundle never named either, so
the change did not change what a bundle means. What Stack still reads of 0.1 machine state is
listed under [compatibility with 0.1](#compatibility-with-01).

## Objects

- **Bundle**: a versioned, shareable definition in a git repo (`bundle.toml` plus files): tools,
  env, services, tasks, bin paths. Contains no machine-specific values.
- **Project**: `stack.toml` lists bundles, adds its own definitions, and resolves conflicts in
  `[override.*]`. `stack.lock` pins each bundle by commit and content hash, and each tool and
  resolvable preset service by requested and exact version.
- **Session**: one running instance of a project on this machine (`.stack/session.json`, indexed
  in the machine state dir): assigned ports, supervisor PIDs, data directories, verification
  results with timestamps, each service's start time, and an optional lease. It records what
  stack started; it is never treated as proof of what is running. The project copy only
  mirrors the machine index for its own path. One naming another directory from a different
  directory (by device and inode) was copied in (committed, cloned, duplicated) and is
  ignored. So is one whose original path's machine index still holds it, or whose services
  the supervisor confirms are gone (the same test `stack gc` uses before dropping a record).
  Otherwise (this directory was moved) it may be the last record of running services: it is kept and reported as
  `session_conflict` naming the original path. Stack keeps `.stack/` out of Git with its own `.gitignore`.

## Composition rule

Layers apply in order: bundles (in `[[use]]` order), then the project. A key defined by two
layers must have equal values, otherwise it is a conflict. `[override.*]` is the only way to
resolve a conflict or replace a value, and every override is reported with what it replaced.

## Versions

`stack.lock` version 4 (`src/runtime/lock.rs`) pins each bundle as before, and every tool and
preset service to an exact release and, for each locked platform, to the exact bytes Stack
downloads for it. A `[[tool]]` or `[[service]]` row has `name`, `kind` (`catalog`, `artifact`,
`system` or `path`), `requested` (as composed), `resolved`, the `platforms` it was resolved for,
and per platform a `[[...target]]` with the `bin` directories that go on `PATH`, optional
`skills_dir` and `env` templates, and its artifacts (`url`, `sha256`, `size`, `format`, `strip`,
`checksum = "upstream" | "computed"`). A service row names the catalog `tool` its preset runs; an
artifact row carries its declaration (`github` or `url`, `asset`, `strip`, `bin`) and, for
`github`, the release `tag`. A listed platform without a target is a recorded miss: the
upstream publishes no build. The text is canonical (rows sorted by name, fields in a fixed
order), carries no machine's name, and is the same whichever machine wrote it; `written_by`
records the release that last wrote it and is not part of what it pins.

Resolution (`src/runtime/resolve.rs`, `src/runtime/catalog/`) maps a request and a set of
platforms to rows. Recipes never call the GitHub API: releases are listed from upstream indexes
(nodejs.org, go.dev, static.rust-lang.org, CockroachDB's release data), from a repository's tags
as Git serves them over HTTPS, or from the redirect of `releases/latest`. Checksums come from the
files and indexes upstreams publish. For pnpm, Mailpit, Meilisearch, Qdrant and generic verified
artifacts Stack downloads each file and hashes it at lock time. PostgreSQL and Valkey are Stack's own builds, released from
`usharma123/stack-binaries`, whose versions come only from its tags (`postgres-<major>.<minor>`,
`valkey-8.1.<patch>`), each asset with a `.sha256` beside it.

- Ordinary `compile` keeps a pin byte for byte while its request is unchanged and resolves only
  new or changed requests; removed requests drop out. `--update` resolves every request and
  reports `moved_from`.
- Locked mode (`compile --locked`, `inspect` once a lock exists, `install`, `up`, `exec`, `run`,
  `status`) never resolves, writes the lock or uses the network: a missing, stale or extra pin,
  or a platform the lock was never resolved for (a `[lock] platforms` entry or this machine's
  key), is `lock_outdated`; a lock above version 4 or one failing its checks is `lock_invalid`.
- Resolution failures (`resolve_failed`) leave stack.lock untouched.
- One exact version applies to every platform. A machine whose platform is a recorded miss
  cannot install that pin (`artifact_unlocked`); stack does not resolve differently per machine
  and installs only verified builds.
- A preset runs the tool of the same name except for redis → valkey, cockroachdb → cockroach
  and nats → nats-server. The `redis` preset accepts only `latest`, `7`, `8` or no
  version, all meaning the newest Valkey 8.1 release; postgres accepts `latest`, a major or an
  exact `major.minor`. An omitted service version becomes a `latest` request, resolved and
  pinned once. Mailpit, Meilisearch, Qdrant and Temporal require stable three-component
  releases at or above the [launcher minimum](user/bundles.md#services). The service check
  applies to requests, resolved releases and reused locks. Stack also verifies that each
  locked target names that release's platform asset, extraction layout and checksum source.
  A standalone tool with the same name has no service version floor.
- Requests the runtime cannot honour fail at compile, before anything is resolved: a
  backend-qualified tool name or an uncatalogued tool without `github` or `url` is
  `tool_unsupported`; a `ref:`, `prefix:` or `sub-<n>:` selector, or any option key, is
  `invalid_tool`. `system` and `path:` are accepted for any name and verify nothing.
- Versions 1 to 3 are read for migration only. An ordinary `compile` rewrites them as version 4
  in one write, keeping every bundle pin and each unchanged request's exact release; a release
  the catalog cannot provide fails `resolve_failed` and leaves the file as it is, so a
  migration never moves a version. Locked operations refuse them with `lock_outdated`. Within a
  major version the presets reuse existing data.
- Every artifact is checked against its recorded size and SHA-256 while it downloads, before
  anything is unpacked. See [Artifact checksums](user/commands.md#artifact-checksums).

## Store

`$STACK_DATA_DIR/store/<tool>/<version>/<platform>-<key16>/` holds one installed entry
(`src/runtime/store.rs`). `key16` starts a SHA-256 over the store format and everything that
shapes the entry (tool, version, platform, the `bin` paths, and every artifact field that
changes what is unpacked), so an entry built for one lock row is never found for another. An
install takes the entry's lock, builds in a hidden sibling, makes everything read-only
(`0o555`/`0o444`), writes a manifest of every path (type, mode, size, SHA-256, link) and a
receipt, then renames it into place and seals the top directory. A reader sees no entry or a
whole sealed one; an unsealed entry is refused. A lookup checks the receipt and the top
directory; `verify` compares the whole tree with the manifest. A command running from an entry
holds a shared lease beside it; `gc` removes only entries that no lock of a checkout still on
disk references, unused for 14 days, whose lease and lock it can take without waiting.

## Runtime contract

- **Ports.** Stack records each checkout's assignments in `$STACK_STATE_DIR/ports.json`.
  The bind probe releases the socket before `compile` returns. Independent state directories
  have independent registries and can assign the same port before either service binds.
  Writers hold an exclusive lock while they plan and replace the file. On Unix, a compile that
  reuses every reservation can read concurrently and checks that the file it opened
  is still current before returning. The same rule applies to service identity tokens.
  Stack assigns ports from 20000-29999 and reuses them across restarts. It excludes the
  system's ephemeral range, where an outgoing connection can hold a stopped service's
  port, and replaces reservations that fall inside that range.
  The next compile using that registry prunes reservations for deleted checkouts. So does
  `gc` once the checkout's sessions are gone. `compile --reassign-ports` replaces every
  unpinned reservation, excluding every port the checkout gives up.
  Projects may pin ports in `[override.services]`. Within one registry, a pin cannot take
  another project's reservation. It can take an automatically assigned port in the same checkout.
  The displaced service gets a new port at the next compile. Stack never assigns service
  defaults such as 5432 or 6379 automatically.
  Before starting, `up` checks every assigned port, including each preset's additional
  ports. A kept service owns its listeners. If another program is already listening,
  `port_conflict` names the reservation (`<service>` or `<service>.<role>`), port and,
  when `lsof` or `/proc` can tell, the holding process. Stack leaves that program and
  the reservation alone. A bind after this check can still cause startup to fail.
  `down` removes the session and keeps the reservations.
  With `up --reassign-ports` Stack retries a port conflict once if no pinned port is
  involved. Only the conflicting reservations move. A primary pin does not pin the
  preset's other ports. The old ports stay excluded throughout reassignment. If there
  are too few free ports, none moves. The retry reports `reassigned_ports`.
- **Fewer round-trips.** `exec`/`run --up` run a live `status` first and `up` only when it finds
  no session, a launching, stale or expired one, or a service that does not verify; the lease is
  carried over unless `--ttl` is given. `exec --install` runs `install` when a pin is missing.
  Both happen before planning, outside the plan's lock,
  within the call's deadline.
- **Generations.** A session fingerprints the composed configuration (excluding tasks), the
  bundle lock and the primary ports. It records additional preset ports in `secondary_ports`.
  Changing one makes the session stale even if its primary is pinned. An older session
  missing these assignments also needs a refresh. When a running service's configuration
  or ports change, `up` first stops the previous generation it owns. When only the
  additional ports of services yet to start have changed, `up` can keep the running services.
  Editing a task changes what `run` runs and keeps the session. Stack also accepts an older
  fingerprint that still matches the configuration with its tasks. `status` reports a
  change as stale. `exec` withholds service endpoints until `up` verifies the new
  configuration. Preset data-version checks remain in force. Incompatible version changes
  fail explicitly and preserve the data without reusing the old process or resetting the database.
- **Verification** happens on every `exec` and `status`, not from the record: supervisor state,
  PID alive, supervisor port equals assigned port, TCP accept, then identity. Postgres and Redis
  connect with the app's own URL and compare the server's data directory to the supervisor's.
  Stack asks this itself over the wire (`src/wire.rs`): a Postgres protocol 3.0 startup (no
  `client_encoding`, so the text comes as psql on a pipe receives it) and the simple query
  `select current_setting('data_directory')`, or Redis `CONFIG GET dir`, and compares the text
  `psql -Atc` or `redis-cli` would print, exactly as before. A Postgres answer must be what
  psql accepts: one RowDescription of one column, rows of that width, CommandComplete, then a
  well-formed ReadyForQuery; notices, parameter changes and notifications between them must be
  well formed too, and RESP lengths are digits as Redis writes them (no sign, no leading
  zero). Text that is not UTF-8 is left to psql. The client fallback runs
  `psql -X`, so `~/.psqlrc` cannot change what it prints. It does so only
  for a URL naming an IP address and port, a user and database for Postgres, and no password,
  query or second host, when no client variable could change the connection (`PG*` other than
  `PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE` and `PGCONNECT_TIMEOUT`; any `REDISCLI_*`), and
  only while the server asks for no authentication and, for Postgres, accepts the plain
  connection (a refusal other than starting up or shutting down may want the SSL or GSS
  encryption psql tries first). Otherwise `psql` or `redis-cli` from the stack's PATH is run
  as before. An error, a refusal, a malformed, partial or oversized reply
  (16 KiB per message, 64 KiB in all) or no complete answer within 5 seconds (3 to connect)
  fails verification; it never falls back to the client.
  A service with an `identity` probe is `instance` only when the probe, run with the app's
  environment minus every `STACK_IDENTITY_*` variable, prints exactly the checkout's token for
  it. The token is random per checkout and service, kept in machine state like ports, given to
  the service as `STACK_IDENTITY_<NAME>`, and part of the configuration fingerprint. The probe is
  bounded (deadline, 4 KiB of output, process-group kill). Services without a probe get liveness
  only, labelled `liveness` rather than `instance`. Probes are trusted bundle code, not a sandbox.
- **Withholding.** Stack matches local hosts and numeric ports against each checkout's
  reservations for both reporting and withholding. The effective value determines which
  service owns a shared address. Mailpit's SMTP host and port form a pair independent of the
  SMTP URL. For Mailpit, Meilisearch, Qdrant and Temporal, a project override that selects
  another server remains available. PostgreSQL and Redis always withhold their client
  variables on verification failure. Endpoints of unverified services are poisoned (`unverified.stack.invalid`)
  rather than unset, because apps commonly fall back to `localhost:<default>`. This covers the
  service's variables whether the stack set them or the command would inherit them from the
  caller, including caller values that are not valid Unicode; every other inherited variable
  reaches the command byte for byte. Whatever host a URL names (IPv4, IPv6, DNS alias) is
  replaced by parsing, keeping credentials, port, path and query. PostgreSQL URIs and keyword
  strings are parsed the way libpq parses them (no fragments, quoted values, several hosts), and
  the `host`, `hostaddr` and `service` parameters that would override the host are dropped. Host
  variables (`PGHOST`, `PGHOSTADDR`, `PGSERVICE`, `*_HOST`) get the invalid host outright, and
  `PGHOST` is set even when absent so libpq cannot use its default. Empty or malformed endpoints
  become a URL that names only the invalid host. Only values that name no host (ports, users,
  databases, passwords) are removed. `STACK_UNVERIFIED` lists affected services, and is
  removed when every service verifies, so a list the caller carried (from an earlier `stack
  env`) never reaches a command. `--require` turns this into a refusal to run.
- **Environment.** A command's environment is composed in process (`src/runtime/env.rs`)
  from the composed manifest, the lock and the store entries of this machine's targets, with no
  subprocess and no cache. `PATH` comes from the manifest, never the lock: bundle `paths.bin`
  in `[[use]]` order, then `[tools]` in composed order (a store entry's `bin` directories, a
  `path:` tool's `<dir>/bin` or `<dir>`, nothing for `system`), then preset services' tools,
  then the caller's `PATH`, each directory once. Variables, lowest precedence first: each tool's
  own (its target's `env`, `{entry}` and `{state}` expanded), the implicit Python variables,
  service connection variables, identity tokens, then the stack's explicit `[env]`. Session
  markers, withholding and secrets are applied on top. `exec` requires every pinned entry to be
  in the store (`tools_not_installed` otherwise) rather than run what `PATH` holds.
- **Secret grants.** A service, task or CLI command names the variables it needs. Stack
  validates the names against the composed stack and the planned environment. The private
  store under `<state>/secrets` is keyed by Git common directory and project subdirectory,
  or by canonical checkout path outside Git. Each writer holds a project-specific lock and
  replaces the mode-`0600` file by rename inside a verified mode-`0700` directory. A pinned
  fnox handles only missing names through bounded `--describe` and `--keys` requests.
  Ad-hoc MCP grants refuse any stored key. Stack validates the complete grant before launch
  and redacts matches in captured output and service logs before bounding or splitting them.
  See [secret grants](user/secrets.md).
- **Leases.** `--ttl` (renewed by `exec`/`run`/`renew`, and by `status` while not yet
  expired; `renew --ttl` changes it) or `--owner-pid` (a long-lived runner, not the
  short-lived shell that ran `stack up`). Owner PIDs must be 1 to 2147483647 (a positive
  `pid_t`); other values are rejected as `usage` before any lifecycle work, never truncated.
  `--owner-pid ancestor:<name>` walks the parent chain of the stack process (kernel process
  info through `procinfo`, no subprocess) and takes the nearest process whose `comm` or
  `argv[0]` basename is `<name>`; none is `owner_not_found` listing the chain.
  The lease records the owner's identity (`lease::OwnerIdentity`: start time, boot id and,
  on Linux, the observer's PID namespace) and `lease::owner_state` judges it Alive, Exited
  (gone, a reused PID, another boot) or Unknown (another or unreadable namespace, an
  unreadable start time); Unknown keeps the lease. Leases without an identity (0.1.24 and
  earlier) stay PID-only; carrying a lease never rebinds it.
  `status`, `up` and `ps` report the lease as one structured `lease` object (`kind`,
  `ttl_secs`, `renewed_at`, `expires_at`, `owner_alive`, `owner_identity`, `owner_unknown`,
  `expired`).
  Reclaimed by `stack gc`, at the start of every `stack up`, and by each pass of
  `stack gc --watch`, an opt-in foreground loop meant to run under a supervisor the user
  chooses. stack installs no background service.
- **GC passes.** A pass reads each machine index entry without its lock and locks only
  candidates (an expired lease, or a gone project); everything is checked again under the
  lock. The pass at the start of `up` try-locks: a busy candidate is skipped and reported, and
  any failure becomes a warning of the `gc` step, so one checkout's `up` never waits on or
  fails because of another's. Standalone `gc` waits for busy candidates. `gc --dry-run`
  reads without locks and writes nothing; it lists the sessions a pass would reclaim and the
  ports and data a deleted checkout would release (or, with `--reclaim-data`, have removed
  where the checks pass).
  Commands register active executions under the lifecycle lock and renew on completion. A
  command that cannot retake the lock within a second leaves an atomic completion record
  (session, token, PID) instead; the next lifecycle operation applies it, but only once it has
  seen that command's process exit, so a running command is never forgotten. GC
  reclaims no session, whatever ended its lease, while an execution it saw running is recorded
  or the command registry holds an entry that runs or was never recorded
  (`session::command_running`).
- **Commands and `down`.** `down` stops the services whatever runs, but is not confirmed
  while a command Stack started for the checkout still runs (`src/commands.rs`). It fails
  `stop_unconfirmed`, one `kind: "command"` detail per command (`pid`, `program` name,
  `started_by`, `running_secs`, `found_by`, `another_checkout`; never arguments); `--purge`
  then removes nothing. Sources:
  - *Registry*: `<state>/commands/<identity>.json` (identity: a hash of the checkout
    directory's device, inode and creation time), under `<identity>.lock`. `plan` registers
    every registered command (not `stack env`) while it holds the project lock `down` takes
    exclusively, before it spawns: coordinator PID, start time and boot, how it was started,
    the program's name; the first spawn on that thread records the command's PID, start time
    and boot (`process::on_next_spawn`); the plan removes it when finished or dropped. An
    entry is live while its command (before that is recorded, its coordinator) is the process
    observed in the same boot. An entry with no command recorded whose coordinator is gone is
    *unrecorded*: never pruned, it makes `down` unconfirmed (`kind: "registry"`) and `status`
    report `commands_error` beside the live entries, until `down --forget-unrecorded` removes
    unrecorded entries alone under the registry lock. A registry file is removed when its last entry ends, but its lock file is never
    removed, and keeps its identity's mark recognised (it records no path for `gc` to
    check). A registry that cannot be read is an error the same way, and that `down` stops only
    the services' recorded processes and groups (no leftover, stray or token-carrier stop, in
    `down` or a supervisor's recovery); one that cannot be written refuses the command.
    `status` lists the live entries and reads no environment.
  - *Mark*: `STACK_COMMAND_MARK`, a hash of the identity, set on every registered command,
    inherited by what it starts, rejected in `[env]`, and removed from every service
    environment. `down` searches environments for it until two passes
    agree (at most 5).
    A search lists every process anew. On macOS it does not read
    one again that an earlier search found without any `STACK_` variable, or with an environment
    macOS hides, less than 5 seconds before, while the kernel's version for it, which `fork` and
    `exec` change, is the same.
  - *Token*: a process carrying the checkout's service token that is exempt (below) is always
    reported: another checkout's with `another_checkout`, a coordinator without its PID in the
    hint.
  - *Older Stack*: each `active_executions` PID still running that no registry names as a
    coordinator is reported once, as `older stack`, by the `down` that removes the session; its
    PID is never in the hint.
  Exempt (`commands::Exempt`): a process some registry proves to be a live command or
  coordinator (PID, start time, boot), or carrying the checkout's own mark (computed, no
  registry needed) or the mark of an identity some registry lock file is for. One snapshot per
  `down`, each process decided once, serves stopping and reporting. Exempt processes are never
  signalled by `down`'s leftover search, `up`'s stray stop, or a supervisor's recovery; a
  leftover group with any exempt member is signalled member by member (every non-exempt member,
  each only while still in the group observed), and a recorded group the same way after its
  leader. Only the `down` process itself is left out of what
  counts: when it is a registered command, or the direct child of the coordinator of an entry
  whose command is not recorded yet. Not found or not promised: listed under "commands still
  running" in docs/user/commands.md, among them a command a live service starts in its own
  process group, which the supervisor stops with that group.
- **Data.** Stack keeps a preset's data under a directory keyed by the project's path alone,
  so a checkout recreated at a path would find its predecessor's databases. Before starting,
  `up` writes the checkout token (see *Checkout token*) to `<data dir>.stack-checkout`. Data
  marked for another checkout is moved, with its marker, to `<data dir>.replaced-<unix time>`
  (never deleted) and named in `warnings`; the new checkout starts empty. Unmarked data, from
  before markers or with an unreadable marker, is adopted. A running service's data is not
  touched. `up` also records each data directory, with the token and the service's supervisor
  identity, in the machine state (`data.json`). Once a checkout is deleted and no session of
  it is left, `gc` reports that data and `gc --reclaim-data` removes it, only while its marker
  still names that checkout, the recorded supervisor confirms the service is not running, and
  no process carrying the token runs. A path names whatever is there when it is looked up, so
  `up` also records where the directory resolved and, once a verified service uses it, its
  device and inode. `gc` reaches it from `/` down that resolved path with `O_NOFOLLOW` at each
  step, requires the same device and inode, reads the marker and removes the tree through the
  descriptors it opened (`openat`/`unlinkat`), and removes the directory's own name only if it
  is still that directory: a replaced ancestor, a link, a copy in its place or a swap after
  the check never redirects the removal. Quarantined `.replaced-` data and data Stack never
  recorded are never removed.
- **Dependencies.** `depends_on` orders starts in waves: a service is requested only once the
  services it depends on verified and passed their declared readiness. `restart` adds every
  service that depends on one it restarts, and `up` stops a running dependent of a service it
  must start again before starting both, so no dependent keeps a connection to a dead
  instance. A dependency outside what `restart` starts is never started by it: it must
  verify and pass its readiness before anything is stopped, and again before each wave's
  setups, or the restart fails `dependency_not_ready` without side effects of its own. A
  `ready_cmd` passes only when it ran and exited 0 in time; one Stack could not run or read
  answered nothing and fails, with the reason in the error. Identity stays per service: a dependent is verified on its own. A service's
  `setup` runs just before it is requested (never for one left running), with the environment
  `exec` would get, so migrations and seeding need not be chained into `run`.
- **Starting.** Each checkout's services run under a supervisor of its own: the `stack` binary
  re-executed as `stack __supervise <dir>`, forked twice into a session of its own, with no
  persistent socket or cross-checkout daemon. `<dir>` is
  `$STACK_STATE_DIR/supervisors/<checkout key>`. Commands talk to it through files: under the
  project lock they replace `spec.json` (each service's argv, non-secret environment, port,
  readiness check, stop signal, data directory, whether it is wanted, and a start counter;
  `shutdown` to stop everything and exit), with a revision one higher, then send `SIGHUP` to the
  pid `state.json` records while that pid still has the recorded process start time, or start a
  supervisor when none runs, and wait until `state.json` reports the revision applied. The
  supervisor holds `<dir>/lock` (`flock`) for life, so two never run for one checkout; a second
  one finds it held and exits. It writes `state.json` atomically: the checkout's path and
  token (from the spec), its own pid and start time, and
  for each service its status (`starting`, `running`, `stopping`, `stopped`, `failed`), pid,
  process start time, process group, port, data directory and how it last ended. Each service is
  spawned directly (a `run` command through `/bin/sh -c`) in a session and process group of its
  own, with signal dispositions reset. Its base environment includes what the command that
  started it inherited (without `STACK_*` or declared secret names), the preset's locale, `STACK_CHECKOUT_TOKEN`,
  `$PORT`, then the stack's composed environment (see *Environment*), which wins. For a
  service grant, the spec additionally names the keys and a one-use socket. The calling
  process serves the grant while waiting for the revision. Both ends check the peer's UID.
  The supervisor checks the full set before adding it only to the service command. A stale
  or unavailable socket cannot authorize a launch. The supervisor redacts the raw output
  stream before the log writer splits it into lines in `logs/<service>.log`,
  each line stamped with the millisecond it was read; logs rotate at 16 MiB. A service is
  `starting` until its readiness passes (its `ready_cmd`, run through `sh` from its PATH and
  bounded at 5 seconds per try, else its `ready_port`, else for Postgres and Redis the assigned
  port, for other presets their own readiness check; a service without any is running once
  spawned), then `running`. `depends_on` orders starts in waves: each wave is one spec change
  that starts its services together, and the next wave is written only once Stack verified the
  wave and its declared readiness passed. A service that exits on its own is `failed` and stays
  so (no restart policy is configurable yet; the supervisor supports a bounded retry count with
  a growing delay, which Stack sets to zero): it is started again only when a command raises its
  start counter. A service that exits while starting fails the start at once with
  `start_failed`, its exit and last lines in the details. Listing what runs (`status`, `exec`,
  `ps` through records, every check of `up`) is a read of `state.json` and a start-time check
  of each pid: no process is started for it.
- **Presets.** Stack retains the data layout of Stack 0.1. The helper
  `stack __preset <preset> <data dir> <port> <pinned version>
  [<role>=<port>...] [templates=<dir>]` initialises the data directory when it is empty or missing and then
  becomes the server. Each preset service runs its own pinned release: its PATH starts with
  the `bin` directory of that release's store entry, so two
  services pinned to different releases of one tool each get theirs, and the server's full
  version, not only its major, must be the pinned one before anything is initialised.
  Postgres: a clone of the template for its server and environment (see *Postgres
  templates*), or else `initdb -D <tmp> -U postgres --auth=trust`, into a sibling
  `.stack-init-*` directory renamed into place, then `postgres -D <dir> -p <port> -h 127.0.0.1
  -k ""`, stopped with `SIGINT`. Redis: Valkey 8.1, through the `redis-server` name its build
  keeps, `redis-server --bind 127.0.0.1 --port <port> --dir <dir> --appendonly yes`.
  CockroachDB, NATS and SpiceDB: their usual single-node arguments, except that their secondary
  ports (otherwise fixed at 8080, 8222, 8443 and 9090) are reserved per checkout in the port registry, as
  `<service>.http` (CockroachDB, SpiceDB), `<service>.monitor` (NATS) and `<service>.metrics`
  (SpiceDB), exported in their variables (`NATS_MONITOR_PORT`, ...) and used by their readiness
  checks, so two checkouts run them at once and each check reaches its own server.
  Mailpit, Meilisearch, Qdrant and Temporal run in their data directories with server
  configuration variables filtered out. Their version checks run in the sealed release.
  Stack probes their [health endpoints](user/bundles.md#services) on loopback and checks
  each assigned listener for liveness. The Temporal CLI also selects its own internal
  loopback ports. Each directory records `<preset>:<major>` (for Valkey, `redis:valkey-<major>`) in
  `.stack-daemon-version`, and reads the record an older Stack wrote under its earlier name
  (both, if present, must agree); existing data whose record differs is refused
  (`incompatible ... data`), Redis-written data is never opened by Valkey (the refusal says how to
  reset or convert it), one without a record is refused as not initialised completely, and a
  server on PATH whose version differs from the pin initialises nothing. A preset's
  [connection variables](user/commands.md#endpoints)
  and a custom service's `<NAME>_URL` and `<NAME>_PORT` are part of the composed environment; a
  project's own value wins. Each preset's server is a `[[service]]` pin at its exact release.
  Run `cargo test --locked --test single_binary_presets -- --ignored` to exercise Mailpit,
  Meilisearch, Qdrant and Temporal together. This downloads real releases, writes synthetic
  data and checks two simultaneous checkouts through restart and purge. It needs Python 3
  and either macOS or Linux with glibc 2.39 or newer.
- **Postgres templates.** `initdb` costs about half a second of CPU and disk per new data
  directory, and checkouts started together contend for both. Stack runs it once per recipe
  and clones the result (`src/pgtemplate.rs`). A template is
  `$STACK_STATE_DIR/templates/postgres/<key>/` (`data/`, the cluster with its
  `.stack-daemon-version`, and `template.json`), about 40 MB.
  - *Key.* A digest of: the `initdb` found on the service's PATH and the `postgres` beside it
    (resolved path, device, inode, size, times; the `postgres` first on PATH must be that same
    file); the install's inputs by metadata, one level each: the install directory, `bin`,
    `lib`, `lib/postgresql` when present, each share directory holding `postgres.bki` (`share`,
    `share/postgresql`, or both when both hold one), its `extension`, `timezonesets` and
    `tsearch_data`, and the `plpgsql` module, each entry with its identity and times, and a
    symbolic link with its text and what it leads to; the arguments; `LC_*`, `LANG` and `TZ` as
    the service gets them; `/etc/localtime` (link and file); the operating system release
    (`uname`); on Linux every `libc.so.6`, `ld-musl-*` loader and `libc.musl-*` in `/lib`,
    `/lib64`, `/usr/lib`, `/usr/lib64` and their `*-linux-*` multiarch directories, and
    `/usr/lib/locale` with its `locale-archive`, by resolved path and identity, read from disk
    because Stack's own Linux binaries are static musl; on Linux
    `/run/current-system/sw/lib/locale/locale-archive` (NixOS's glibc looks there before
    `/usr/lib/locale`), the same way, and which of `LOCPATH`, `LOCALE_ARCHIVE` and `LOCALE_ARCHIVE_*` are set
    empty (glibc ignores them then, as unset); the user; the platform; a format version
    (`stack-pg-template-4`: a template recorded under another is rebuilt, and removed by `stack
    gc`). No key is made, and `initdb` runs, when the share directory or the `plpgsql` module is
    not found, a link dangles or loops, a PATH entry before `initdb` is empty or relative, an
    install has an unsettled change (see below), or (Linux) no system C library is found or one
    of those library directories exists but cannot be listed, a value of `LC_ALL`, `LC_COLLATE`,
    `LC_CTYPE`, `LC_MESSAGES`, `LC_MONETARY`, `LC_NUMERIC`, `LC_TIME` or `LANG` holds a `/`
    (glibc looks for that locale below its locale directory), or `LOCPATH`, `LOCALE_ARCHIVE` or
    any `LOCALE_ARCHIVE_*` is set and not empty (any occurrence, duplicates included): glibc then
    finds locale data in ways Stack does not track, so such services, typical Nix shells on Linux
    among them since they export `LOCALE_ARCHIVE`, pay a plain `initdb`, about half a second per
    new data directory, instead of a clone. Locale data changing does not delay keying as an
    install entry does. Not keyed: a C library a server finds through its own `RPATH`, file
    contents (an edit in place shows only through the times it changes), and the IPv6 lines
    `initdb` writes into `pg_hba.conf` depending on whether
    `::1` resolved, which do not matter while the preset listens on 127.0.0.1 only. The key
    includes device numbers, so a volume renumbered across boots orphans its templates until
    `stack gc`.
  - *Lookup during install.* After verifying the store entry, `stack install` uses the same
    `service_specs` as `up`. When the template store exists, install checks the release's
    `bin` and its place on the service's PATH and can run `postgres --version` directly with
    the service's complete environment and working directory. The probe shares the warm's
    deadline and cancellation and runs in a session swept on exit. If install dies, the
    macOS session helper stops the probe's group on loss of the control pipe. On Linux,
    `PR_SET_PDEATHSIG` stops the native server's single-process version check. A script
    could leave a worker behind, so Linux keeps the preset helper unless the release's
    server is a regular ELF file and neither `LD_PRELOAD` nor `LD_AUDIT` supplies code.
    Both paths run the actual server. A failed, interrupted, truncated or mismatched
    probe cannot give a cache hit. For a verified server major, `pgtemplate::cached`
    keys the recipe from that same environment, checks that the install has settled and reads
    the record through `generation` (stable directory identity, matching format and recipe,
    fully flushed or same boot). The record must be a regular file of at most 16 MiB.
    Only then can install report `cached` without running `stack __preset`. The cluster
    digest is checked at clone time. `STACK_TIMINGS=1` reports `postgres_template.lookup.hit`
    for a direct hit and `postgres_template.total` for the whole warm.
  - *Build.* On a cold install or a miss, the service's own `stack __preset postgres ... warm`
    checks the server, key and record with the time left in the budget. This repeats the
    probe on a miss. When the template store is absent, only the helper probes. It runs
    with the argv, environment and working directory `up` gives the supervisor, so
    `initdb` sees exactly what that start's would (`pgtemplate::warm`). The store seals
    the directory read-only after installing all files. A fresh release is eligible
    immediately when the receipt identifies that directory and full key, and the newest
    input change time matches the seal with subsecond precision.
    The build still checks the full recipe again before publishing. Other changes in the last
    two seconds make `up` use `initdb` directly. A warm waits once, then skips a still-changing
    install. A warm also skips a held `<key>.lock`. It builds exactly as a start does, without making
    a data directory (a build kept for one data directory only is discarded); `initdb`'s
    standard output is discarded, since install's is its result. The helper bounds itself:
    `warm=<ms>,<pid>` gives its budget (60 seconds, less when the call's deadline is nearer; at
    most 10 minutes) and install's pid. A helper whose parent is not that pid when it starts (its
    install died first) builds nothing (an install that is its PID namespace's init, pid 1, is
    accepted: nothing in the namespace outlives it); after that a thread compares `getppid`
    with it every 50 ms and cancels the helper once it differs (adopted by another), so a killed
    `install` leaves no warm holding the lock. The budget or that cancellation kills the version probe or
    `initdb` with its process group (`process::output` under the helper's deadline and
    cancellation; cooperative otherwise, so the settle wait can defer it by up to 2 seconds); the
    helper checks both right after the version probe, whatever the probe wrote (one that printed
    its version and then hung past the budget is `stopped`, never `cached`), and
    `build` checks both just before the rename that publishes. A build past that check can still
    be renamed into place as its install dies or its time runs out: a complete, flushed template
    like any other, which a start checks (generation, digest, identity edit) before cloning; it
    costs only the cache space. Install runs the helper through `process::capture_swept`: a
    session of its own, swept however the helper ends (also when it is killed from outside, so
    its `initdb`, in a group of its own, does not outlive it), and a signal stack receives passed
    on, as to a setup, after which install stops with `cancelled`: the install step stays
    recorded as completed, with what it installed, and the interrupted warm is a failed
    `postgres_template` step. Install waits 5 seconds past the budget before killing the helper.
    Install rejects a helper report (one JSON line) or version stream over 64 KiB. As
    root nothing is run (`up` refuses Postgres as root). The install step reports
    `built`, `cached` or `skipped` per service. A failed helper produces a warning with
    the end of its standard error (at most 1 KiB, escaped). If the sweep cannot confirm
    the processes stopped, the entry includes `cleanup` and any `reap_error`. A warning
    names the version probe or `initdb`, including in a cancellation's details. A direct
    probe cannot publish anything. A helper interrupted before it can report, or whose
    report cannot be read, may have already published, so the warning calls its outcome
    unknown. These warnings leave `install` successful. If the template is still missing or
    the key has changed, the first start that needs it builds it under `<key>.lock` with
    `initdb` into `.build-<key>-*`, the marker written and flushed, a digest of every entry of
    the cluster (path, kind, mode, size, inode, link count, modification and change time), the
    recipe checked again, the record written and flushed, then on macOS one `F_FULLFSYNC` (the
    one flush of the drive's cache per template, off the path of later starts; on Linux `fsync`
    already is that), then one rename to `<key>`. A template that could not be fully flushed
    records the boot it was built in (`kern.bootsessionuuid`, `/proc/sys/kernel/random/boot_id`)
    and is built again after a restart; with no boot id it is not kept. No template is built for
    a major release whose layout is not verified (below); its data directories are made by
    `initdb`. A build the identity edit would refuse (an unverified `pg_control_version`, a
    checksum that does not match, a WAL segment without the layout's magic, long header or
    identifier; checked before anything else) is discarded, never published and never used: it
    may be damaged, so `initdb` runs at the data directory. Only a build that passes and whose
    `postgresql.conf` has the values `initdb` picks on an unconstrained machine
    (`max_connections = 100`, `shared_buffers = 128MB`, checked on 17 and 18) is published; a
    build that passes with other values is renamed to the data directory being made and used for
    it alone, and a later start tries again. Other starts wait for the lock (up to 60 seconds,
    then run `initdb` themselves) and clone the result. Only a complete build is renamed into
    place; the next builder removes what one that died left, and a template whose record names
    another recipe is replaced. If the build's `initdb` fails (the template's volume is full, or
    `templates/` was removed), the failed build is discarded and `initdb` runs once at the data
    directory; if that fails too, both errors are reported.
  - *Clone.* `clonefile` of the directory on macOS, and nothing else: on another volume, or a
    filesystem that cannot clone (HFS+), `initdb` runs at the data directory, since a copy saves
    little and would need every file flushed. On Linux Stack tries `FICLONE` per file (Btrfs,
    XFS) and falls back to the sparse copy used for snapshots. For each copied file,
    Stack checks both lengths against the original and compares the copy with the template
    byte for byte, including holes, before `syncfs` and the identity edit. On a mismatch or read
    error Stack discards the copy and runs `initdb`. The template stays if its metadata digest
    still matches. Neither a successful reflink nor a macOS directory clone incurs these reads.
    On Linux, CI's `services` jobs exercise both the copy-and-`syncfs` fallback on the runners' ext4
    filesystem and the `FICLONE` success path for Postgres templates on a loop-mounted XFS
    (`reflink=1`) image (checking shared extents with `FIEMAP`); a snapshot save and restore run
    on the same mount and must report `reflink`, and on ext4 `copy` with its warning; Btrfs is
    not run in CI. Stack never starts
    a server on a template. After each clone the template's digest is taken again and must be
    the recorded one: any write, chmod, link, rename or new entry since the build changes some
    change time, which cannot be set back, so the clone is of what was built; otherwise the
    clone is discarded, Stack tries to retire the template (see *Retiring*) and `initdb` runs.
    The record a start clones by and the directory it clones are one generation: a start without the lock
    takes the directory's identity before and after reading the record and, if a rebuild
    replaced it meanwhile, reads it again under the lock. On a filesystem with whole-second
    times a template is cloned only once 2 seconds old (its builder excepted). Clones refresh
    `used` without the lock.
  - *Identity.* `initdb` gives each cluster a random system identifier (in `pg_control` and in
    the long header of each WAL segment) and a mock authentication nonce; clones would share
    them. Physical replication, `pg_rewind`, WAL archives and backup tools such as pgBackRest
    tell clusters apart by that identifier, and `pg_resetwal` cannot set it. So each clone gets
    a new identifier made as `initdb` makes it (seconds, microseconds, process id) and a new
    nonce. The edit is made only for a `pg_control_version` whose layout was verified with
    `offsetof` against the installed server headers: 1700 (17.6, 17.11, 17.12: nonce at 256,
    checksum at 288, WAL page magic `0xD116`) and 1800 (18.6, 18.7: nonce at 257, three bytes of
    padding, checksum at 292, magic `0xD118`); the identifier is at 0 in `pg_control` and at 24
    in a long WAL page header in both. The stored CRC-32C must match at the layout's offset, and
    every WAL segment must carry the layout's magic, the long-header flag and the old
    identifier, before anything is written; exactly the identifier, the nonce and the checksum
    change, and the two files are flushed before the rename. Any other version, a mismatch, or a
    big-endian target (Postgres stores these in native order; only little-endian is verified)
    runs `initdb`. When the edit fails on a clone for any reason (contents it refuses, damage to
    the clone since it was made, a full disk), the clone is discarded; if the
    template's lock can be taken, the template itself is then checked as the edit checks a copy
    (read-only, under that lock), kept if it passes and, if it is refused, Stack tries to
    retire it (see *Retiring*); then `initdb` runs. Nothing else in a never-started cluster
    names it or its path: `-D` gives the data directory, `postmaster.pid` and `postmaster.opts`
    appear only once a server runs, and there are no tablespaces or logs. What still comes from
    the template: file times and the time of its checkpoint in `pg_control`.
  - *Retiring.* A template that changed since its build, or that the edit refuses, is never
    used for a data directory: every start that clones it checks it and runs `initdb`. Before
    that `initdb`, the start tries to remove the template: it waits up to 5 seconds for the
    template's lock (so a held lock delays the start's `initdb` by up to that long), and under
    the lock removes it only while its record is still the one the clone was made by (a rebuilt
    template's record differs), by renaming it aside in one step. The service's log says what
    happened, also when that `initdb` fails: removed; kept because the template itself passes;
    the lock could not be taken within the wait, so nothing was checked or removed; already
    replaced or gone, so nothing was removed; or left in place because the lock could not be
    opened, or the record could not be read, or the template could not be checked or renamed,
    with the error. A later start that clones a template still there tries again.
  - *Collection.* `stack gc` removes a template whose install's inputs changed or are gone, one
    with an unreadable record or another format, one not fully flushed from an earlier boot, one
    no clone was made from in 14 days (`used`), and builds or removals a process left. Each is
    judged under its recipe's lock, taken without waiting, and only while the directory is still
    the one listed; one locked by a build is skipped. `gc --dry-run` takes and releases the same
    locks and lists, under `templates`, what a pass would try to remove; a pass can still leave
    one in place (a rename that fails), and does not list templates in its result. A clone that
    refreshes `used` after `gc` judged a template may still see it removed: its own copy is
    complete and checked by then, and the next start builds again. Lock files stay. Removing the
    templates directory by hand is safe only while no build runs (a lock file unlinked under a
    builder lets a second builder in).
  - *Leftovers.* A `stack __preset` killed while making a data directory can leave a
    `.stack-init-*` staging directory beside it, possibly with the identity half edited. It is
    never moved into place (Postgres would refuse it), and nothing removes it; this was already
    true with `initdb`.
- **Stopping.** A stop is a spec change: the supervisor sends each unwanted service's group its
  stop signal (`SIGINT` for Postgres, `SIGTERM` otherwise), `SIGKILL`s the group after 10
  seconds (Postgres gets `SIGQUIT`, its immediate shutdown, a second before), and kills what a
  leader left in its group before reaping it. A readiness command runs in its own process group.
  When the command ends, times out or loses its service, the supervisor kills that group before
  reaping its leader. It then watches the group without sending it further signals. Shutdown
  waits for live members, including a child still exiting after the kill. Zombies do not hold it
  up. While waiting, the supervisor records the remaining group numbers in `state.json` under
  `unconfirmed_probe_groups`. If the process table stays unreadable for a second, the supervisor
  exits with an error. The waiting command checks those groups again and reports
  `stop_unconfirmed` if it cannot show them gone. A group number alone is never authority to
  signal a process. `down` writes `shutdown` and waits until every recorded process is gone and
  the supervisor exited; then it reconciles recorded PIDs and ports as before, including ports
  from an older generation. Query and stop failures preserve ownership records. Success requires
  those processes dead and ports closed. A reserved port is Stack's to wait for only when a
  running or starting service, or a live recorded process, is behind it. A foreign listener on a
  reserved port is reported in `conflicts`, not stopped and not a failure.
- **Records.** Every process in `state.json` is recorded by pid, process start time and boot
  (Linux `/proc/sys/kernel/random/boot_id`, macOS `kern.bootsessionuuid`; not `kern.boottime`,
  which macOS rewrites when the clock is stepped); a record without a boot, or
  from another boot, names nothing alive and is never signalled. A request gets a revision above
  both the spec's and the last one the supervisor acknowledged, and a `spec.json` or
  `state.json` that exists but cannot be read is `state_invalid` (or an I/O error), not a fresh
  start, so an acknowledgment only ever comes from a supervisor that read the request. That holds
  on every look, not only the first: one that goes bad while a command waits for the
  acknowledgment or for services to stop ends the wait with that error, and is never taken for
  a dead supervisor to replace, for services gone, or for a record to settle over (a command
  reads the state again after staging its write, and keeps one it can no longer read). A
  supervisor starts over a `state.json` it may not read only when a directory is in its place;
  any other read error stops it before anything starts. Both records carry
  `schema_version`. Plain records use 1. A spec with store leases needs 2. Service
  grants require a version 4 spec so older supervisors cannot launch without a grant.
  A state with unconfirmed readiness probe groups needs 3 so an older reader cannot
  discard those groups and report a successful shutdown. Managed endpoints and their
  dependent services require a version 5 spec. State with a credential generation also
  needs 5. Each record uses the highest version its remaining fields require. Clearing
  the last generation leaves state at version 3 if any probe groups remain, otherwise 1.
  Stack reads an unversioned record from 0.1.24 or earlier
  as version 1. A newer version yields `state_invalid`. `up`, `restart`, `down` and `gc` stop, start, write and
  remove nothing on its word, `up` checks both records before its port check could take a
  listed-as-gone service for a stray, and a supervisor refuses to start over such a state. A start asked of a
  service already running is consumed by it: it is not started again when it later exits. A
  start asked while it is stopping is kept, and starts it once the stop completed. The
  supervisor retries a `state.json` it could not write every pass; if services run without a
  published record for 5 seconds it stops them all, and the waiting command sees no
  acknowledgment. Its readiness checks run every 10 ms at first and back off to once a second
  for a service still starting after 2 seconds; `up` checks every 5-25 ms for 2 seconds, then
  less often up to every half second, and checks a service only while the supervisor no longer
  reports it starting, keeping a check that passed. At the deadline a service never checked is
  reported "not verified before the deadline", apart from one whose check failed.
  `supervisor.log` is cut to its last 256 KiB, from a line, once it
  passes 1 MiB: at start, and by the running supervisor itself, which checks its size every
  pass.
- **A supervisor that dies.** When the supervisor is killed its services keep running (on Linux
  each service's main process gets its stop signal through `PR_SET_PDEATHSIG`, checked against
  its parent after it is set). They are listed `orphaned` and are not verified. Every command
  that starts a supervisor first stops what the dead one left, and a new supervisor does the
  same before it starts anything; `down` does it without starting a supervisor. What is stopped:
  the processes of each recorded group and every process carrying the checkout's token that
  started at or after the service's recorded start (2 s slack), in this boot. A group is
  signalled while its recorded leader is still the recorded process and leads it. Its members
  are looked up between two checks of that leader: while the same leader lives before and
  after, the group number was held throughout and only processes of the leader's session can be
  in it; if the second check fails the whole look is discarded. Members of an accepted look are
  remembered and stopped by pid even after the leader exits, but are not signalled one by one
  while the leader handles its stop signal (a Postgres postmaster stops its backends itself):
  only once the leader exited, with the service's stop signal, and at the `SIGKILL`. A leader
  pid now held by another process means the group is gone. While waiting, the processes
  carrying the token are searched again every 250 ms (each search reads every process's
  environment), and once more before anything is reported gone. A process that is in a leaderless group
  but cannot be shown to be the checkout's (its environment unreadable) is never signalled: the
  result is `stop_unconfirmed`, and no replacement starts and no data operation runs while it
  lives. A descendant that left the group and does not carry the token is not found. Signals go
  through `src/stopping.rs`, the path `up` and `down` use for strays: on Linux through a pidfd
  opened before the process is checked again (without pidfd support nothing is signalled and
  the stop is unconfirmed); on macOS by pid right after the check, which leaves the gap
  docs/user/guarantees.md describes. A supervisor whose directory is removed stops its services
  and exits; one still running for a deleted checkout with no session left is shut down by `gc`
  under the checkout's lock, then its directory is removed.
- **Sessions of Stack 0.1.23 and earlier.** Such a session's `provider` record names the
  retired supervisor's binary and state directory; Stack's own sessions record
  `provider.supervisor = "stack"` and its directory, and still write the old binary field,
  empty, because Stack 0.1.24 to 0.1.28 require it. Control of the old sessions' processes ended at 0.2.0:
  `up`, `restart`, `status`, `logs`, `down` and snapshot restores refuse the session with
  `session_stale`, naming each recorded process and whether it is alive, and the hint gives the
  `rm` of the session records once they are stopped. Nothing is asked of that supervisor and no
  program is run. `gc` keeps such a record and reports `gc_incomplete` with recovery commands.
- **Checkout token.** Every service gets `STACK_CHECKOUT_TOKEN` in its own daemon environment
  (never in `[env]`, so no task or `exec` command has it): a hash of the checkout's
  path, device, inode and creation time, so stable for one directory and different for one
  recreated at its path. A listener on a reserved port whose environment carries it was
  launched by a supervisor for this checkout even when no record accounts for it (a service's
  child left behind). `up` stops
  it, its token-carrying ancestors and the token carriers of its process group; `down`, once
  every recorded process is gone, stops every process still carrying the token, listening or
  not, including ones started while it stops, and does not confirm while one lives. On macOS
  the environment is read from `KERN_PROCARGS2` past exactly `argc` arguments; a token passed
  as an argument is not one. Each process is observed before and after its
  environment is read, and each signal is bound to the PID and start time observed (through a
  pidfd on Linux; on macOS by a check right before the signal, with the gap described under
  a supervisor that dies). A listener
  whose environment cannot be read (another user's, or a macOS platform binary's) is foreign.
- **Installing.** `install` runs the compile, trust and install steps of `up`
  and nothing after: no session, no stop, no start. It is locked like `up`.
- **Logs.** A service's stdout and stderr are pipes to its supervisor; one thread per service
  writes its log and rotates it past 16 MiB to one older file, so rotation never races a writer.
  Pumps hand it records (at most 64 KiB of line plus its stamp) through a queue bounded at 1 MiB
  per service: a pump waits up to a second for room (backpressure on the service's pipe), then
  drops and stops waiting until a record fits again; the supervisor's own lines never wait; every
  drop is counted and noted in the log as a stamped `[stack]` record. A write that fails part
  way is cut back off with `ftruncate`; where that fails too, or a crash cut a record, the writer
  finds the file ending without a newline when it opens it and ends that line first, so a note
  or record written next is never read as part of the cut one (the cut record itself stays, the
  one record not as it was read). Log files are opened through a descriptor of the checkout's
  `logs` directory (`O_DIRECTORY | O_NOFOLLOW`) with `openat(O_NOFOLLOW)`, rotated with
  `renameat` in it, and must be regular files; a service name is one path component (see
  `manifest::valid_service_name`), checked when a manifest is composed, when a cursor is parsed,
  and again when a log is opened. Every log file the writer makes begins with a header line,
  `# stack log <generation>`, the generation 128 random bits: the file is made under
  `<service>.log.new`, headed, and only then renamed into place, so no file of this writer is
  ever seen without one (an empty file found in its place is headed first); readers skip it. A
  cursor (log file device, inode and generation, byte offset after the last whole record, and a
  check of that record: FNV-1a of its length and first 64 bytes) lets `logs --cursor`, MCP
  `stack_logs` and `logs --follow` read only what was written since, following one rotation and
  reporting a `gap` for output rotated away or truncated, with no compile and no re-read window.
  A file is the cursor's only if it shows it: same device and inode, same generation, and the
  same record before the offset (a log file is only appended to, so that never changes). A file
  on a recycled inode has another generation, so the read reports `rotated` and returns the
  oldest file kept; one of the same generation cut by hand (shorter, or another record there),
  or whose header was cut away, is `truncated` and read again from its start. Files an older
  writer made have no header: the record check alone tells them apart (a file holding the same
  record at that offset cannot be told from the cursor's, and one shorter than the cursor is
  taken for it truncated, as before). A `v1` cursor (device, inode, offset) shows nothing: it
  reads the oldest file kept from its start, reporting `rotated`. A read that ends at the end of
  the rotated file returns the start of the newer one, the same place, so a rotation after it
  costs nothing. A record
  in the newer file that the rest of a read's byte budget cannot hold is left for the next read,
  whole; only a record longer than a whole read's budget is ever returned cut.
  The pipes end with the supervisor: a service that writes after its supervisor died gets
  `SIGPIPE` (or `EPIPE`) and may exit. `logs <service> --tail N` reads the supervisor's
  `logs/<service>.log` (and the one older rotated file), at most its last 1 MiB, never following. `--since-start` keeps lines
  stamped at or after the start Stack recorded, to the millisecond.
- **Deleted projects.** At `up` the machine index records the supervisor (Stack's directory) and
  the project directory's device and inode, plus its creation time when the filesystem exposes
  it. Creation time detects inode reuse after deletion; older records and filesystems without
  creation times retain device/inode checks. When the directory is gone, or a different
  directory now has its path, GC has Stack's supervisor stop what it recorded for the checkout
  (each process only while its pid and process start time match, so a reused pid is never
  signalled) and drops the record once nothing recorded runs; its supervisor directory goes once
  no session of it is left. Live, unknown, transitional and incomplete-launch states retain the
  record and return `gc_incomplete`, as does every service of a session Stack 0.1.23 or earlier
  started (its supervisor is not asked; the result carries recovery commands). A confirmed
  stopped service with no live recorded PID permits release. Unrelated listeners remain
  untouched. Nothing is recreated, and data is kept. While ownership remains unresolved, a new
  directory at the old path gets `session_conflict`.
- **Machine-wide view.** `ps` reads the session index, `ports.json`, `identities.json` and the
  data record (`data.json`) without locks (each is replaced atomically) and checks liveness
  only: pid existence and TCP accept. It never runs identity verification. Sizes count the
  blocks of what is inside each data directory without following links.
- **Moving.** Stack keys each checkout's supervisor directory and new data directories by the
  project path, the checkout token includes the path, and running services carry both. So `mv`
  refuses while anything recorded for the old path may run (live pid, open port, supervisor not
  reporting stopped, launch in progress, a process carrying the token the directory had at the
  old path, which a move keeps computable since device, inode and creation time stay). It holds
  both paths' project locks, checks each data directory recorded under that token as `gc`
  does (`hold`: resolved location, `O_NOFOLLOW`, same device and inode, marker), and only then
  rekeys reservations and tokens, renames each held directory (`renameat` from the held
  parent, then confirmed by device and inode, renamed back otherwise) to Stack's data directory
  for the new path (`$STACK_STATE_DIR/data/<key>/<service>`), writes the new token into its marker and the data record, and
  moves the session (re-stamped with the directory) and completion records. Data moves and
  registry changes are undone if a later step fails.
- **Purging.** `down --purge` removes an existing checkout's own data after `down` confirmed
  the stop, under the same project lock and before the supervisor may stop: each data-record
  entry of this path whose token is the directory's own goes through the same reclaim as `gc
  --reclaim-data` (resolved location, `O_NOFOLLOW`, device and inode, marker, supervisor
  status, token carriers, removal through the held descriptors). Settled entries leave the
  record; the rest are kept and reported. It then removes the checkout's supervisor directory
  (records and logs) and releases the path's reservations and tokens.
- **Concurrent access.** Compile, renew, execution registration and lifecycle operations share
  a per-project advisory lock released by the kernel on process death. Each JSON write uses a
  unique temporary file and atomic replacement, flushed with `fsync` first. On macOS that is
  not `F_FULLFSYNC` (what `File::sync_all` asks for): that flushes the drive's whole cache,
  checkouts starting together queued behind one another for it, and it only adds durability
  across power loss, which Stack does not claim (Postgres too uses `fsync` there by default).
  After a power loss a replaced record can therefore come back unreadable, not only older. A
  session record has the recovery rule below; the port and identity registries, `data.json`,
  init records and data markers do not: an unreadable one fails `state_invalid` until it is
  repaired or removed by hand (removing the identity registry issues new checkout tokens, after
  which existing markers name no checkout and their data is refused, never reused).
  `up` records all of a checkout's data directories in `data.json` with one write, binds them
  with one, and writes its launch record once with what the supervisor already shows. A session record that changes ownership or what
  was launched is waited for on disk (`up` when not finding the same verified launch running,
  `restart`, `down`). One where all that changed is executions in progress, a lease renewal or
  when services were last verified (`exec`, `status`, `env`, and `up` finding the same verified
  launch running) is not, and a machine crash may leave such a record empty or partial on
  filesystems that do not flush a file's data before replacing it. A session record (the
  machine index's or the project copy) that exists but cannot be read or parsed is a state of
  its own, never no session, an expired or a stale one, and the other copy does not stand in
  for it: `status`, `exec`, `run`, `env`, `up`, `restart` and the commands that use the record
  fail `state_invalid`, naming `stack down`, and start nothing; `gc` (and its pass in another
  checkout's `up`) reports it and stops, reclaims, releases and removes nothing of that
  checkout (whichever copy is damaged, expired or not), going on with the others; `gc
  --dry-run` lists it the same way and plans nothing for it; `ps` marks it `unreadable`. Each
  names the checkout where the supervisor's `spec.json` or the port registry does, else the
  record. Only `stack down`, under the checkout's lock, recovers it. It reads both copies once
  (what decides one is unreadable is what any removal is compared with). With the supervisor's
  own records of exactly that checkout (`spec.json` naming its path and its directory's token,
  and a `state.json` that acknowledged a request (`applied` at least 1, at most the spec's
  revision), records every service the spec ever asked to run, and names every process with
  its boot), it stops what they show as `down` stops anything, each process only while its
  pid, start time and boot match (a record of an earlier boot names nothing alive, which is
  how a checkout is recovered after a reboot), and only while the state stays that evidence
  throughout the wait. Every read of `state.json` in this path must itself name that
  checkout's path and token (a `state.json` written by Stack 0.1.23's supervisor names none and
  is no evidence); the supervisor signalled is the one named by a state read that passed that
  check, and every write of `spec.json` or `state.json` is staged completely in a temporary file
  (its mode set on that file, never on the path after publishing), then re-reads the file it
  replaces (the spec must still be the very file checked, the state must name the checkout),
  with nothing but the rename after that check. A write cannot be made atomic with its check
  against a program that replaces files in Stack's own state directory; the window left is
  exactly the instant between that check and the rename, and nothing is signalled on
  unidentified state. With no supervisor
  directory at all there is nothing to stop, and the record is cleared when what can be
  checked holds: no supervisor record, no port reserved for this checkout, no process seen
  carrying its token (a process whose environment cannot be read is not seen). Commands
  Stack started are looked for as in every `down` (registry and mark). `down` reports exactly
  that (`recovery_checked`), not that nothing runs. A port reserved, a process seen carrying
  the token, no token, or a supervisor directory without usable evidence refuses. Either way
  each copy is moved to a private name beside it that is never read as a record, checked to
  be the same file with the same bytes, and only then unlinked; one that changed is put back
  without replacing anything at its path (both kept and named if something took it), and one
  that appeared is kept and named. Without that evidence, or on a stop it
  cannot confirm, it fails `state_invalid` and keeps every record, reservation and data
  directory. Every Stack command writes session records under the checkout's lock, so none
  races this; another program, or a Stack with another `STACK_STATE_DIR` (whose lock is
  another file) writing the project copy, is what the comparison guards against. Nothing here
  claims durability across power loss.
  The machine session index is authoritative if a crash interrupts updating the project
  mirror.
- **MCP execution.** Unix process groups bound command descendants. Output is drained through
  nonblocking pipes with fixed-size tails; neither a full pipe nor a detached descendant can
  extend collection beyond command completion or the deadline.
- **Cancellation.** One signal handler, installed when the first command starts, passes
  SIGINT, SIGTERM and SIGHUP on to the process group of every command running then. For a
  user's command (`exec`, `run`, MCP calls) Stack then goes on waiting, kills the group 10 seconds
  after the first signal or at the second, and reports the command once it is done; the MCP
  server then answers the call and exits with 128 + the signal; no call waiting to start is
  admitted after the signal, by a call ending, roots arriving or input ending alike (a batch
  such a call was in is owed nothing more for it). A service's `setup` is run the
  same way, and the signal cancels the start whatever the setup's exit status: `up` and
  `restart` run no later setup, request nothing more, and fail `cancelled`. A signal that comes
  as the command exits, too late to reach it, is still owed. The handler only records a
  signal; a separate thread acts on it, and may run late on a busy machine. A command's run
  therefore returns only once every signal that arrived while it was running was acted on,
  and no command starts while a signal that already arrived is still unhandled, so a signal is
  never judged after the step it cancelled. A provider command gets the
  signal and Stack ends at once, as before. A command that exits on its own leaves what it
  started running, as under a shell, unless a signal was its, including one that arrived as it
  exited and is acted on only after: its leader is then reaped only once that signal was
  handled, and its group gets the signal and, for a user's command, is killed first. Groups are
  named and unnamed under one lock with the spawn and the reap, so a signal never reaches a
  group ID that may have been reused. A
  command attached to a terminal stays in Stack's foreground group and is passed only SIGTERM,
  as its own PID: the terminal's own interrupt and hangup already reach it.
- **Projects without services** never start a supervisor: `down`, `status` and `exec` have
  nothing to reconcile.
- **Service data.** A preset's data directory is the one the supervisor last ran it with, else
  the one `data.json` records for the path, else the one an older session recorded, else a new
  `$STACK_STATE_DIR/data/<checkout key>/<service>`, created on first start (see *Presets*). A
  directory inside the state directory of the tool Stack 0.1 ran services with is never written,
  moved or removed (see [compatibility with 0.1](#compatibility-with-01)). Stack knows it before the first start. Init tasks run
  after verification, through the same planning as `stack run`, once per data directory; a
  service's `setup` is the hook that runs before every start. A marker in Stack's state records
  the directory as the data record does (resolved location, device and inode) and a digest of
  the init list and task definitions, so a recreated directory re-runs init and a changed list
  is reported `stale`, never re-run silently. `init` is composed apart from the service
  definition and excluded from the session fingerprint. Snapshots (postgres and redis only)
  copy and replace only the data directory recorded for the checkout (held as `gc
  --reclaim-data` holds it), only while its service and its dependents are confirmed stopped,
  keyed by the Git common directory, and restore by exchanging a complete sibling copy into
  place through the held directory, every service or none (a journal lets a failure or crash
  be undone, judged by which directory is where, before it commits), then write the init
  markers in one write and bind the record to the new directories. Copies clone where the
  filesystem can and report how: `clonefile` (macOS: one `clonefile` of the tree, or for a
  restore, which fills a directory it journaled empty, of each directory in it; where that is
  refused, `fclonefileat` of every file), `reflink` (Linux: `FICLONE` of every file),
  or `copy` when any file was written again, with a warning giving the logical size of the
  files that were (their length, not the blocks the copy takes nor a count of writes: Apple's
  own count leaves out a compressed file). A result is a clone only when the clone call
  succeeded for every file, and a file is counted as copied only when it went through a
  transfer that cannot share extents: `sendfile` on Linux (a read and write loop where the
  kernel refuses it before a byte moves) or `fcopyfile` on macOS (data, extended attributes,
  times, mode and ACLs, without `COPYFILE_CLONE`); never `std::fs::copy`, `io::copy` or
  `copy_file_range`, which may clone without saying so. `reflink` means the kernel accepted
  `FICLONE` for every file; a filesystem may still store a very small file's data inline
  (Btrfs) rather than share it. On Linux a regular file is given its
  source's permission bits and no set-user-ID, set-group-ID or sticky bit (directories keep
  their mode bits); on macOS those bits are left to the system (`COPYFILE_STAT` drops the
  set-user-ID and set-group-ID bits across a `nosuid` mount), and the permission bits are
  checked after the copy and set if `fcopyfile` missed them.
  On Linux the fallback copies the ranges reported by `SEEK_DATA` and `SEEK_HOLE` at
  their original offsets and sets the length for trailing holes. A zero-length report,
  non-seekable file or unavailable extent seeks before the first transfer take the
  sequential path. A seek error after copying starts fails the copy. On macOS
  `COPYFILE_DATA_SPARSE` with `COPYFILE_DATA` lets `fcopyfile` preserve holes when
  possible and copy normally otherwise. Both paths count holes in the logical size.
  A data tree must stay on one filesystem. A mount beneath it (another device without mount ids, or on
  Linux another mount id, a single file mounted over included) is refused with
  `snapshot_unsupported`, by the descriptor-relative check data removal uses: one present when
  the command starts before anything is copied (every service's tree, the snapshot's
  `data/<service>` judged on the generation directory's mount), one that appears while copying
  when found after a copy or a failed copy (the copies removed as far as they can be, nothing
  saved or replaced). A restore also refuses a destination that is a mount point (as held and by name) or holds one,
  before copying and again before its journal (`snapshot_unsupported`; one replaced or covered
  by another directory since it was checked is `snapshot_failed`; one absent when planned must
  still be absent: a mount point there is `snapshot_unsupported`, anything else
  `snapshot_failed`). After that only the root is checked, by `swap_in`: a mount blocking the
  swap fails it and the restore rolls back; one added beneath the destination moves aside with
  the old data, which cleanup keeps (`old_data_kept`) rather than remove across a mount.
  The `state_dir` and advisory `storage` checks in `doctor` share a descriptor for the
  state directory. Stack resolves aliases, opens the resolved components one at a time
  without following links, and opens the store (or its nearest existing parent) relative
  to the held state directory. A path outside it gives `unknown`. The clone check and
  device comparison use the same open directory. Linux tries `FICLONE` on two
  `O_TMPFILE | O_EXCL` files, reporting `unknown` if they cannot be created. macOS
  queries the volume's `VOL_CAP_INT_CLONE` capability through `fgetattrlist`.
  Where no anonymous file can be used, the write check asks the kernel for write and
  search access. Neither check creates a scratch name that could be replaced before cleanup.
  Restored data carries the
  init state it was saved with (done, failed with the tasks completed, or none). The instance check compares the server's
  reported directory (from `-D`/`--dir`, not stored in the data) with the supervisor's, so
  restored data verifies as the restoring checkout's. See [service data](user/data.md).
- **Partial failure.** `up` returns completed steps, whether services may have been started
  (`changed`), and `retry_safe`. Arbitrary setup is not rolled back.

## Distribution

`git+<url>?ref=[&dir=<subdir>]` pins a commit (other parameters are rejected); `oci:<registry>/<repo>:<tag>` pins a manifest digest; `path:` pins
a content hash. A bundle's content hash is identical across transports (deterministic archives).
Every transport holds a bundle to one rule: regular files and directories with UTF-8 names, `.git`
and `.stack` excluded. Hashing refuses a symbolic link or special file anywhere in the tree
(`bundle_invalid`) instead of skipping it, so nothing is readable through a bundle that its hash
does not cover; `bundle.toml` is read only as a regular file, OCI layers carrying excluded
directories are refused at extraction, and each `paths.bin` entry must name a real directory
inside the bundle (no `..`, absolute path, link or excluded directory), checked when the bundle
is loaded and again when it is composed.
OCI bundles are artifacts (`application/vnd.stack.bundle.v1`) with one deterministic tar.gz layer.

OCI credentials (`STACK_OCI_USERNAME` / `STACK_OCI_PASSWORD`) are bound to the one origin the
operator names in `STACK_OCI_REGISTRY` (scheme, host and effective port). They are offered only
when that origin challenges a request for a reference naming it; references, redirects and
challenges cannot widen the scope, other registries are reached anonymously, and credentials
without a valid binding fail closed (`oci_credentials_unbound`). Authorization is scoped to the
original registry origin. Bearer token realms must share that origin or appear explicitly, as
origins, in `STACK_OCI_AUTH_REALMS`. HTTP is allowed for exact loopback
hosts or the explicit development opt-in `STACK_OCI_PLAIN_HTTP=1` (exactly `1`; empty, `0` or
`false` keep HTTPS); an HTTPS origin can never downgrade to HTTP. Token
requests do not follow redirects, and upload/registry redirects do not receive another origin's
authorization header.

The OCI bundle cache is shared by every project on the machine. Installing a digest takes a
lock beside its cache directory, rechecks it, extracts into a uniquely named staging directory
and renames only a complete extraction into place; failures remove the staging directory.
Extraction accepts only regular files and directories and is bounded at 256 MiB of file
content and 10,000 entries (`bundle_too_large`), since a digest bounds the download, not
what it expands to. The whole gzip stream is read through that budget before publication, so
its length and CRC are checked; only zero padding may follow the tar end marker, and nothing
may follow the single gzip member. Directories are created with default permissions rather
than their archived modes, and cleanup grants the owner access first, so no mode can leave a
staging directory behind.

## Compatibility with 0.1

Stack 0.2 still reads what a 0.1 release left on the machine, and changes none of it it cannot
show is its own. Items marked temporary are removed in 0.3.0.

- **Locks.** Versions 1 to 3 are parsed (`src/lock.rs`) only to migrate them on `compile` and to
  refuse them with `lock_outdated` elsewhere.
- **Generated files.** A writing compile removes the three files Stack 0.1 generated under
  `.config/` for the tool it installed with, only as regular files reached through no link whose
  first line is the header Stack wrote, then the directories that leaves empty.
- **Sessions.** Sessions of 0.1.24 to 0.1.28 ran under this supervisor and are stopped as
  Stack's own; `status` on an older lock with such a session says `down` still stops it.
  Sessions of 0.1.23 and earlier are refused (temporary, see *Sessions of Stack 0.1.23 and
  earlier*), and their supervisor specs' `MARKER_ARG` is accepted and ignored (temporary).
- **Data.** A preset data directory under the state directory of the tool 0.1 ran services with
  is found (through `data.json`, the session, or that tool's state for the path) and read, never
  written, moved or removed: `up` refuses with `start_failed` and the `mv` that moves it under
  `$STACK_STATE_DIR/data`, restores refuse the same way, and `down --purge` and
  `gc --reclaim-data` keep it. The version record's older file name is read as a fallback and
  never written.
- **Accepted no-ops (temporary).** `down --keep-supervisor` and `--stop-supervisor` (MCP
  `stop_supervisor`), `inspect --all-skills` (MCP `all_skills`), `gc --stop-orphans` (MCP
  `stop_orphans`) and `setup --force`. The blanket template check on `[tasks]` bodies is
  temporary too.
- **`stack init --detect`** still reads the old tool's project file for plain pins, as an
  onboarding hint.

## Decisions

Choices that are easy to revisit by accident, and why they were made.

- **One MCP surface.** Stack does not proxy the fnox MCP server or any other. Each has its own
  error contract and failure modes; agents get one contract from Stack.
- **Stack installs tools itself.** Stack 0.1 delegated installation to an external tool manager
  and embedded that tool's lock in `stack.lock`, so what a pin meant, and how it was checked,
  depended on another program's release and configuration. Stack now owns a small catalog, one
  lock schema (version 4) and a store, and checks every byte itself; a tool outside the catalog
  is a verified artifact, `system` or `path:`.
- **Generic artifacts hash the download at lock time.** Upstreams publish checksums in no common
  form, so a declared artifact is downloaded once per platform when it is locked and its digest
  recorded (`checksum = "computed"`); every later install is checked against that.
- **Stack builds PostgreSQL and Valkey itself**, in `usharma123/stack-binaries`, for macOS
  arm64 and for Linux against glibc 2.28, each archive published with its SHA-256. The `redis`
  preset runs Valkey 8.1 (BSD-3-Clause), which speaks the Redis 7.2 protocol; Redis itself is no
  longer provided. Data Redis wrote is refused, never converted, so nothing is changed without
  the user's say.
- **Default lock platforms are the release matrix**, not the compiling machine. A lock that
  covers only a laptop gives a fresh Linux CI runner nothing. `macos-x64` is excluded: Stack's
  PostgreSQL and Valkey builds do not cover it, and adding it would change every existing
  lock's coverage. A project may list it.
- **Skill discovery reads the store.** Each pinned release's skills are found in its store entry
  from the lock alone, with no process started, so the answer is the same in every worktree.
- **Stack resolves secret grants itself.** Stack composes the environment and runs the program,
  and redacts what it granted. fnox asking to remove a protected variable is a warning rather than an
  error, because fnox lists every `env = false` key whether requested or not.
- **Secret values under 8 bytes are refused in captured output.** Replacing every occurrence
  of a short string mangles output. This is a usability limit, not a security property;
  revisit it if real projects hit it.
- **Skills are linked by Stack** into the project's `[skills] dir`, recording each link, so a
  link it did not make is never replaced or removed.
- **`status` of a checkout with nothing started exits 0.** Agents run `status` as their first
  look at a worktree; exiting 1 there read as a failed command and cost a round trip. "Not
  started" is proven with the evidence `down` confirms a stop with, never inferred from a missing
  session: only when no session, supervised service process, registered command or unreadable
  registry says otherwise, `status` reads the supervisor's record strictly (an unreadable one is
  no proof) and searches every process once for the checkout's token and command mark. What it
  finds is reported as `found` and makes the checkout `started`, so an unverified service exits 1
  as before. The hot path (a session exists) does not search. A `down` that did not
  confirm leaves a marker (time and error, no process identities) that only `status` reads: it
  keeps a session-less checkout started until a `down` confirms, so `status` never contradicts
  the last `down`. Identities were tried and dropped: they had `down` reason about processes it
  can no longer show are the checkout's. A supervisor record at this path written for another token
  is another checkout's: listed as `other_checkout`, never counted as this one's (`up` here stops
  it first). The search is one pass and best effort, as `down`'s is. A confirmed `down` also leaves no
  session, so it reads as never started: nothing of it runs, and reservations and data are
  reported elsewhere (`ps`, `down --purge`). `healthy` stays false when services were declared
  (nothing was verified); `started: false` and `passed: true` carry the difference, so `passed`
  keeps matching the exit code. Asserting that services are up is `data.started and
  data.healthy`, or `exec --require-all`/`--up`, not the bare exit code.
- **Task caching is deferred.** Most tasks depend on services, and a cached `test` would replay
  results from a different database state. Only tasks with `services = []` could be cached.

## Not covered yet

- The end-to-end suite runs natively on macOS and Linux (`tests/e2e/native.sh`) and in Docker;
  CI defines a job for each OS, but a workflow definition is not evidence that it has passed.
  x64 macOS is not exercised by the service scenarios.
- Identity probes are opt-in; services without one, and presets other than Postgres and Redis,
  are liveness-only.
- Artifact checksums cover what Stack downloads. `system` and `path:` tools, and what a tool
  downloads once it runs (npm or Python packages), are not covered. An entry already in the
  store is checked by its receipt on use; its whole tree is compared with its manifest only on
  install over it and, for fnox, by `stack doctor`.
- Stack's PostgreSQL and Valkey builds cover macOS arm64 and glibc Linux on x64 and arm64; Intel
  macOS and musl Linux have none.
- No catalog tool declares a skills directory yet, so skill discovery finds none.
- OCI auth is env credentials or anonymous tokens; no Docker credential helpers.
- Unattended expiry needs `stack gc --watch` running under a supervisor of your choice.
- Deleted-project cleanup depends on what was recorded at launch; it refuses rather than guesses.
- Agent productivity has not been measured beyond single observations; see
  [pilot-protocol.md](pilot-protocol.md).
