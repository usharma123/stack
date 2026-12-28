# What Stack guarantees

What follows holds for what this page calls generally available; anything else is said where it
differs.

## Scope

- **Postgres and Redis** are generally available. Stack locks an exact release, starts
  the server on loopback by default or on a private Unix socket on request, and checks the
  server's reported data directory before each command. Both presets support init tasks,
  snapshots and `down --purge`.
- **Experimental presets** include CockroachDB, Mailpit, Meilisearch, NATS, Qdrant, SpiceDB
  and Temporal. Stack locks and starts them, reserves their [application ports](commands.md#endpoints)
  and checks liveness. Instance verification requires an [identity probe](identity-probes.md).
  Snapshots exclude them. Their arguments, readiness checks and variables may change in any
  release. SpiceDB's in-memory datastore does not survive a restart.
  For HTTP readiness Stack sends a direct loopback request without `curl`, proxies or redirects.
  The response must have a status below 400 and Stack must finish reading its body within five
  seconds. A response it cannot read, such as one with an oversized header, fails the check.
- **Services of your own** (`run = ...`) are checked for liveness only unless they declare an
  identity probe, and labelled that way.
- **Platforms.** macOS 13+ and Linux on x64 and arm64; Windows is not supported. Where a
  guarantee below depends on the platform, it says so: on Linux, signals bound to a process
  need pidfds (kernel 5.3 or later), and without them Stack signals nothing and reports
  `stop_unconfirmed`; macOS has no such handle and leaves the gap described under stopping.
- **Launch verification.** `up` and `restart` report success only once every service they
  started passed its check; a launch that did not finish verifying is recorded and reported as
  `launch_incomplete`, so a later command does not take it for verified. A check is what the
  bullets below describe for that kind of service, nothing more.

## Guarantees

- **Bundles are pinned by commit.** `stack.lock` records each bundle's commit and content hash.
  Moving a tag upstream changes nothing until `stack compile --update`, which reports what
  moved.
- **Versions are exact.** Every tool and preset service is locked to an exact release
  (`3.13` → `3.13.16`), so a fresh machine installs the same versions after upstream releases
  more. `up`, `exec` and `status` refuse a missing or stale pin, and `exec` refuses to run
  when a pinned release is not installed rather than use whatever `PATH` holds. A command's
  environment is composed afresh each time from `stack.toml`, `stack.lock` and the store
  entries they name; nothing about it is cached.
- **Downloads are checksummed.** Every artifact Stack downloads must match the size and
  SHA-256 in `stack.lock` before a byte of it is unpacked, or the install fails with
  `artifact_mismatch`; a platform with no recorded build cannot be installed at all. Not
  covered: `system` and `path:` tools, which name no release, and what a tool downloads itself
  once it runs (npm or Python packages, for example). `artifacts = "required"` makes a missing
  build on any listed platform an error at compile time. See [artifact
  checksums](commands.md#artifact-checksums).
- **Installed tools are read-only.** Each store entry is sealed before it appears (directories
  and executables `0o555`, other files `0o444`) and carries a manifest of every file. Stack never
  changes an entry in place. Commands check the receipt and refuse an unsealed entry.
  `stack doctor` and `stack install` also compare the installed files with their manifests for
  the tools and presets the project pins for this machine. `stack gc` removes an entry no
  checkout's lock references once it has gone unused for 14 days.
- **Conflicts are never silent.** If two layers set the same key differently, `compile` fails
  and lists every conflict. Only `[override.*]` resolves one, and the output says what it
  replaced.
- **Checkouts sharing a state directory get distinct ports.** Stack records assignments in
  `$STACK_STATE_DIR/ports.json`. A reservation does not hold a socket open. Two checkouts
  using different state directories can reserve the same port before either starts. If
  another checkout is listening when [`up`](commands.md#up) checks the port, plain `up`
  reports `port_conflict` and leaves both the listener and the assignment alone.
  A program that binds after the check can still cause startup to fail.
  Stack automatically assigns ports from 20000-29999 and keeps them across restarts.
  It avoids service defaults and the system's range for outgoing connections, which could
  keep a stopped service from starting again. It replaces automatic assignments from an
  earlier version that fall in that range. Bundles cannot pin ports.
  Stack reserves additional HTTP, gRPC, UI, monitoring and metrics ports per checkout the
  same way. Temporal also allocates ephemeral loopback ports for its internal services.
- **Stack checks connections before each command.** Before `exec` and `run`, Stack checks
  PostgreSQL and Valkey using the app's URLs in legacy mode. With
  [authenticated endpoints](local-endpoints.md), it checks the process and generation,
  authenticates directly, then compares the server's data directory with the checkout's.
  A service can change after this check. Other services can add an [identity
  probe](identity-probes.md); without one they are checked for liveness only, and labelled
  that way. The address of a service that fails is replaced with `unverified.stack.invalid`, so
  an app that falls back to `localhost` fails loudly. `--require` refuses to run instead, as
  `run` does for the services a task's `services` list requires (every service when it is
  omitted).
  `stack env` applies the same rules, but only when it runs: a shell or direnv that loaded it
  keeps those values afterwards.
- **Configuration changes need a fresh start.** A session records a fingerprint of the
  compiled configuration services see (everything but `[tasks]`) and ports. After a change,
  services count as unverified until `stack up`, `exec --up` or `run --up` restarts those the
  session was running, all together. Adding or editing a task needs
  no restart. A session started by Stack 0.1.22 or earlier, whose fingerprint included tasks,
  needs one restart after its first task edit.
- **Lifetimes are owned.** A session can be leased for a TTL or to a process. The owner is the
  process the PID named when the lease was taken (its PID, start time and boot, and on Linux the
  PID namespace it was seen from): the lease ends when that process exits or the machine
  restarts, never kept alive by a later process given its PID. When that cannot be told (another
  PID namespace, a start time that cannot be read, a process status this process may not read)
the lease is kept and `owner_unknown` says
  why; a lease Stack 0.1.24 or earlier recorded is checked by PID alone (see
  [leases](commands.md#leases)). Expired sessions
  are reclaimed by `stack gc` and by every `stack up`, but never while a command is running in
  them, whether a TTL ran out or the owner exited. The pass in `up` never waits for, or fails because of, another checkout. A checkout counts as
  deleted only once its path is gone and the mount it was on is there to show it: a lookup
  refused or failing, a volume that is not mounted, or a bind mount that is not mounted (even
  one of the same filesystem), leaves everything of it as it is, and so does a record that
  names no mount (an earlier Stack's, on Linux, or one naming no filesystem at all). A mount
  point left at a checkout's path while its volume or bind mount is not mounted, or another
  volume mounted there, never stands in for it: only a command run in the checkout adopts what
  is at the path, and `gc` updates a record only from the very mount it names (see
  [gc](commands.md#gc)). For a deleted
  checkout, `gc` stops what Stack's supervisor recorded for it, each process only while its pid
  and process start time still match the record, and drops the record once they are gone.
  Services Stack 0.1.23 or earlier started under its retired supervisor are never stopped: that
  supervisor is not asked, and `gc` reports `gc_incomplete` with commands to inspect and stop
  them yourself.
- **Stack stops only what it can show is the checkout's.** A process is the checkout's when
  Stack's supervisor started it and it is still the process recorded (pid, process start time
  and boot), when it is in the process group of a recorded service whose leader is still the
  recorded process, or when it carries the checkout's token in its environment and started no
  earlier than its service did. A process Stack cannot show is the checkout's is never
  signalled; if one may still be running, `down` reports `stop_unconfirmed` and no service is
  started and no data restored or reset while it lives. A descendant that left its service's
  process group and dropped the token from its environment is not found. Neither, by `down` or
  `gc`, is one that left its process group and then runs a macOS system binary (`/bin/sleep`,
  say), because macOS shows nobody the environment of its own binaries. Each signal is bound
  to the process just checked. On Linux it goes through a pidfd opened before the check, so it
  reaches that process or none; a kernel without pidfds (before 5.3) gets no signal and the
  stop is `stop_unconfirmed`. macOS has no such handle: the check and the signal are separate
  calls, so a process that exits in between, and whose pid is handed to a new process in that
  instant, would receive the signal instead. A group is signalled by its number on macOS only
  right after its leader was checked again, with the same gap.
- **A command cut short sweeps its session and reports whether cleanup was confirmed.** `exec` and
  `run` with `--timeout`, `--json` (even without `--timeout`) or over MCP start the command in a
  session of its own, so it has no controlling terminal (opening `/dev/tty` fails with `ENXIO`,
  and stdin is `/dev/null`). Plain `exec` and `run --timeout` inherit stdout and stderr unless
  Stack supplies [managed passwords](local-endpoints.md), when it filters both through pipes. When the deadline passes, the call is cancelled before the retirement
  decision closes, a forwarded `SIGTERM`/`SIGINT`/`SIGHUP` interrupts the command (even if the
  wrapper exits promptly on the first signal), or the grace after a forwarded signal ends, Stack
  kills the command's primary process group while the direct child stays waitable and then sweeps
  visible live processes and thread groups still in that session, whatever secondary process
  group they moved to, before returning; when a task, or anything it starts, moves to a secondary
  group, Stack sweeps that group as part of the session and reports whether cleanup was confirmed. Stack never
  sends a numeric group signal to an unpinned secondary process group: on Linux each secondary
  process is signalled individually through a `pidfd` opened before its identity and session
  are rechecked, after verifying `/proc` matches this exact PID namespace (`/proc/self/stat`
  and `/proc/self/status` `NSpid`), checking the opened `/proc` mount ID in `/proc/self/mountinfo`,
  and treating a zombie thread-group leader with live sibling threads as live; on macOS an
  in-session helper (reparented to PID 1, in its own group) forks a single-threaded disposable
  child that joins each secondary group with `setpgid(0, pgid)`, verifies afterwards via its own
  kernel-reported `getpgrp()` and `getsid(0)` that the now-pinned group still belongs to the
  command's session, and only then calls `kill(0, SIGKILL)` on its own pinned group. Only the
  identified helper itself (matched by PID and start time while its pipe stays open) is excluded
  from sweeps; any descendant that joined the helper's process group is never excluded and is
  reported as `unverifiable`. A process that completed `setsid` before targeting left the session
  and is not signalled: a daemon, a service `stack up` started, or a nested timed command.
  Concurrent detachment right at the instant a signal is dispatched can still be hit by that
  signal, and this window concerns only processes descended from the command itself that were in
  its session and detach at that exact instant (never unrelated processes in another session):
  on Linux, primary-group signalling serializes with membership changes under the kernel lock
  against the unreaped leader's reserved group ID, while a secondary-group member calling
  `setsid` between Stack's final session check and `pidfd_send_signal` can still receive the
  signal; on macOS, both primary-group signalling and the helper's own-group signalling use
  XNU's process-group iteration, where a member completing `setsid` between the kernel's
  `p_pgrpid` check and `psignal` can still receive the signal. Stack assumes exclusive wait
  ownership of the children it spawns and a stable non-auto-reaping `SIGCHLD` disposition (the
  `stack` binary resets inherited ignored `SIGCHLD` to default at startup and fails closed if it
  cannot; library callers fail closed if `SIGCHLD` auto-reaps or cannot be inspected, skip
  numeric signalling if waitability is lost with `ECHILD` or cannot be inspected, and still
  attempt reaping on inspection errors). When `SIGTERM`/`SIGINT`/`SIGHUP` arrives while an
  eligible user command overlaps one of Stack's own non-passing provider commands (such as
  `stack_doctor` alongside `stack_exec` over MCP), Stack closes new command admissions and defers
  its default termination action while eligible user commands retire and sweep their sessions.
  Signal dispatch stays active. One cooperative 17-second budget starts when the dispatcher reads
  the first report or a returning caller first sees it pending, whichever comes first. It covers
  registry access, forwarding, retirement, the exit path and up to 500 ms for diagnostics.
  Later signals do not restart the clock. The dispatcher and exit fallback request at most
  10 ms per timed wait. Scheduling, a system call in progress and one final wait can delay exit.

  Stack preserves unconfirmed cleanup reports through each command's signal-arrival boundary.
  It attempts to write the command name, PID and details to stderr outside the registry.
  If the registry stays busy, even on the first signal, Stack attempts a generic warning
  instead. If time runs out or the writer cannot start, the warning may be missing. Stack
  terminates with the original signal. If raising it returns (for example as Linux PID 1),
  Stack exits with `128 + signal` without flushing stdio.
  Attached terminal commands that do not accept forwarded `SIGINT`/`SIGHUP` never claim deferred shutdown
  for those signals and take Stack's immediate default action. When an explicit MCP
  `notifications/cancelled` discards a call result whose session cleanup was unconfirmed and
  deferred shutdown did not take ownership of that command's report, Stack still sends no JSON-RPC
  reply and attempts a bounded best-effort warning to stderr; at most one cancelled-call stderr
  writer runs at a time, and additional warnings while that writer is occupied (or if its thread
  cannot start) are dropped and counted internally (not shown in CLI or MCP results) rather than
  accumulating blocked threads.
  `stack mcp` installs signal handling before accepting requests, including when it runs as
  Linux PID 1. Signals inherited as ignored stay ignored. When a signal reaches only user
  commands, the server allows running calls to reply within the same 17-second budget.
  It exits with `128 + signal`, even if a client has stopped draining output. A reply can
  be incomplete or missing. Closing input alone starts no shutdown timer.

  Stack waits up to two seconds in total per process for its other stderr diagnostics,
  including argument errors and progress. It can abandon a blocked writer at exit and
  skips further diagnostics once that budget runs out. A closed or full stderr leaves the
  command's exit status intact. A warning before launch can still spend the command's
  remaining time. This limit leaves inherited descriptors unchanged. Programs using them
  directly handle their own output. Outside signal shutdown, a blocking stdout or MCP
  transport still needs a reader.

  **Limits:** `cleanup.status: "confirmed"` means two consecutive complete scans of the process
  table observed no remaining live processes or thread groups in the session. Each Linux
  scan holds one open `/proc` directory for namespace and mount checks, listing and process
  metadata. Processes and mount options can still change during a scan. Two clean scans
  reduce the risk of missing a worker that forks and exits after its PID was listed. Without
  kernel containment they cannot rule it out. An incomplete or unbound result can clear if
  two clean passes follow before the budget expires. The two-second session
  sweep limit is a cooperative deadline checked between scans, during per-PID enumeration and
  between member signals (blocking syscalls or directory reads precede per-PID budget checks and
  can overrun without a known maximum); leader reaping waits up to one second outside the process
  registry before handing an unstopped leader to a background reaper thread and reporting
  `still_running` (last observed) only if cleanup was otherwise confirmed (any earlier
  `unverifiable` status is retained). If the reaper cannot start, Stack reports the failure
  and keeps the child for a nonblocking reap. The signal dispatcher collects any remaining
  exit status without signalling the group again.
  On macOS, Stack prepares the helper and runs the session launch outside the registry lock.
  Signals arriving during launch count toward cancellation and reach the group once Stack
  has a waitable child. Older macOS versions use private FIFOs in `/tmp`, unlinked before
  launch, so unrelated commands cannot inherit the helper's control descriptors on exec.
  The two-second startup limit covers the handshake after `spawn()` returns. The 500 ms
  shutdown limit covers waiting for EOF on the acknowledgement pipe.
  Timed and captured commands share one budget from planning through execution.
  Stack checks it just before spawning.
  A synchronous spawn or helper handshake already in progress can finish after the deadline,
  leaving no time to wait for the command.
  On macOS, a primary group whose members have just exited can still refuse a signal with
  `EPERM`. Stack rescans within the two-second budget. When only the refusal persists, Stack
  allows 250 ms from the end of the first refused pass. A complete scan that finds no member
  of that group clears the refusal even if other groups remain. An incomplete scan cannot
  clear it. If another error stops cleanup while the refusal is unresolved, `unverifiable`
  reports both reasons and the combined process IDs, excluding members found gone.
  Cleanup is reported as `unverifiable` (never `confirmed`) whenever observation is incomplete —
  a mismatched `/proc` PID namespace, `/proc` mounted with `hidepid`, ambiguous stacked `/proc`
  mounts or unreadable `mountinfo`, directory iteration errors, or unreadable live processes or
  thread counts (Stack still signals visible bound members when safe) — when a secondary-group
  process needs a `pidfd` on a Linux kernel before 5.3 or under a seccomp policy denying
  `pidfd_open`/`pidfd_send_signal`, when a secondary group on macOS needs an unavailable
  in-session helper or shares the helper's group, when waitability is lost or uninspectable, when
  nonblocking reaping fails, or when the sweep budget expires after signals were sent before
  survival could be re-observed. Processes Stack lacks permission to kill (another user's, after
  `sudo`) persist and are reported as `still_running` (last observed) or `unverifiable`. When
  cleanup is not confirmed, Stack reports that instead of confirming session cleanup: timeouts
  keep exit 124 (`timed_out`) and report `cleanup` (`"confirmed"`, `"unverifiable"`, or
  `"still_running"`, with `reason` and last-observed `pids`, plus `reap_error` if leader reaping
  also failed) in `error.details[0]` for captured timeouts after command start and on stderr for
  plain CLI; unconfirmed interruptions add `data.cleanup` in `--json`/MCP results and write to
  stderr on plain CLI; wait, pipe-read, or standalone consuming-wait/reap failures after spawn
  retain `exec_failed` while surfacing any observed exit status, reap error and teardown cleanup
  status (omitting `cleanup` when no cleanup outcome was recorded). A command that ends by itself
  in time (with no deadline expiry, cancellation or forwarded signal) keeps what it started
  outside its primary group, as before.
- **`down` confirms only what is gone.** `down` reports a checkout confirmed only once its
  services' processes are gone, their TCP listeners closed, and no command Stack started for it
  (`exec`, `run`, an MCP call, a service's `setup`) still runs, or could be
  shown to. `down` itself signals no such command, and no process the registry shows to be
  another checkout's command, whatever its
  environment holds: it stops the services and reports `stop_unconfirmed`, and so does every
  later `down` while one runs, and `--purge` removes nothing. Every command is registered, by
  its own PID, start time and boot, before it starts, under the checkout directory's identity
  (kept by `stack mv`); a registry that cannot be read, or an entry whose process was never
  recorded, is never taken as nothing running (the latter until `down --forget-unrecorded`). What a command left running is found by the
  mark it inherits. Only the `down` process itself is left out, when it is the command. Not
  promised (see [commands still running](commands.md#commands-still-running) for each): a
  leftover whose environment cannot be read or was cleared; a process forked after `down`'s
  last search; an older Stack's commands beyond the first `down`; a command a service starts in
  the service's own process group, which ends with the service; and a recreated directory that
  inherits the old inode on a filesystem without creation times.
- **Data is removed only where Stack recorded it.** `down --purge` and `gc --reclaim-data`
  remove only the data directory `up` recorded, reached with no link followed, as that same
  directory, its marker naming the checkout. A mount found during preflight keeps the whole
  directory. A mount found during deletion stops the walk. Avoid mounting over or moving
  directories during cleanup. [gc](commands.md#gc) explains what can already be gone.
- **Grants are scoped to one service, task or command.** Stack keeps the built-in values in a
  private plaintext store outside worktrees. It never writes a grant's values to `stack.lock`,
  generated configuration or session and supervisor records. It redacts literal matches in
  service logs and output captured with `--json` or MCP. Uncaptured terminal output can show
  values. See the [limits of grants](secrets.md#boundary).
- **Failures say what happened.** `up` reports which steps finished, whether anything changed,
  and whether a retry is safe. Deadlines report `timed_out` and keep the launch record, so
  `status` and `down` still work. A signal that cancels a service's `setup` is `cancelled`,
  never a success, and nothing more is started after it.
- **Skills match the pins.** A listed [agent skill](skills.md) belongs to the exact release
  `stack.lock` pins.
- **Results are structured.** A CLI command that returns a result prints it, given `--json`, as one object on one newline-terminated line of stdout, even for argument errors
  (`gc --watch` one per pass; `--help`, `--version`, `hook`, `completions` and `errors --markdown` print text; `stack mcp` speaks JSON-RPC instead; see [reading results](agents.md#reading-results)),
  and every error has a stable, [registered](errors.md) `code` and a `message`, a `hint`
  (the site's own, or the code's default), `retryable`, `details` with the specifics where
  there are any and, where the fix is unambiguous, a machine-readable `next` step.
  Argument errors are `usage` and exit 2. Text for people shows a control character other than newline and tab escaped;
  JSON, printed documents and scripts, and what `exec`, `run` and `logs` pass through are not changed (the name before a log line is escaped). `stack mcp` returns the same object as each tool call's `structuredContent`. Git never prompts.

## Security model

Stack isolates checkouts from each other's mistakes, not users or processes from each other.

The [doctor security report](commands.md#doctor-and-setup) observes OS support, policy and
enforcement separately. It makes no changes to host policy. Its `ok` field confirms the
report ran even when a probe was denied or inconclusive.

- **Default presets trust loopback.** By default, services listen on `127.0.0.1` without authentication. Postgres
  uses `trust` authentication, Redis starts without a password, CockroachDB uses `--insecure`
  and SpiceDB uses
  a well-known development key. Mailpit accepts any or no SMTP credentials in plaintext.
  Meilisearch, Qdrant and Temporal allow unauthenticated access. Any process on the machine,
  of any user, can connect to them.
  Do not put data in them that other local users must not read or change, and do not run
  Stack on a host shared with users you do not trust.
- **Managed passwords restrict client access.** Both opt-in modes require authentication.
  PostgreSQL uses SCRAM-SHA-256. Valkey receives `AUTH` before it identifies its directory.
  TCP lacks encryption and a replacement listener can receive the Valkey password. The
  Unix option disables TCP and Stack checks the peer's user, PID and process generation.
  Neither mode protects against code running as you. Avoid putting connection URLs in
  arguments. Secure physical copies of PostgreSQL data, including its salted verifier.
  See [authenticated local endpoints](local-endpoints.md) for the limits.
- **Your user is the boundary.** Stack, its supervisors, its services and `stack mcp` run as
  you, with your files and environment. The supervisor's records are readable by your user
  alone, but any process running as you can read or change Stack's state, including the secret
  store, and run fnox for keys outside a grant. Instance tokens and identity checks distinguish
  instances without authenticating anyone.
- **Bundles and tasks are code you run.** A bundle's tasks, `setup` commands, identity probes
  and service commands run with your privileges. Review a bundle like any other dependency.
- By default an MCP agent can act on every checkout Stack knows about. Machine-wide label
  purges need `--allow-host-purge`. [`stack mcp --scope DIR`](agents.md#restrict-checkout-selection)
  restricts checkout selection, disables fleet and shared snapshot calls and skips startup
  GC. It cannot confine what commands do once admitted.

Reporting a vulnerability: see [SECURITY.md](../../SECURITY.md).

## Environment

Stack composes every command's environment itself: the store entries' `bin` directories and the
variables their tools need, `[env]`, and the services' connection variables. No other tool's
configuration in the project, a parent directory or your home changes what a locked release
means. Put application variables and tasks in `stack.toml` or a bundle. `STACK_SESSION` and
`STACK_COMMAND_MARK` in `[env]` are rejected, since Stack sets them itself.

[All docs](../README.md)
