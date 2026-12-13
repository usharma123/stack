---
name: verify-stack-ports-mcp
description: Model-check Stack's port registry across checkouts sharing a state directory (compile, compile/up --reassign-ports, pins including one configured over a port the checkout was given, the ephemeral range, down --purge, gc, checkouts out of reach or deleted, interleaved compiles) and the stdio MCP server's admission (worker and waiting bounds, the reader's bounded queue, per-checkout order, independent work, cancellation, batches, signals against admission, input ending), with Rust state machines for log cursors (file generations, recycled inodes), --follow and CLI parsing. Use when changing src/ports.rs, src/project.rs port requests, up's port check or --reassign-ports, src/mcp/server.rs, src/logs.rs, src/supervisor.rs log reading, or src/main.rs's run and --project parsing.
---

From the repository root, run `.cursor/skills/verify-stack-ports-mcp/check.sh`, or `verification/check.sh ports-mcp`. It needs bash, Java 11+, git, curl, sha256sum or shasum, and Cargo. The runner downloads the TLA+ v1.7.4 jar to `target/verification/tla2tools.jar` and checks its SHA-256 on every run, a cached copy included. It checks `PortAndMcpContract.tla` under every config in `expected.tsv`, then runs the Rust tests in `rust-tests.txt`. The list names library tests by path, integration tests as `tests/<crate>.rs <name>`, the binary's own as `src/main.rs <name>`. Set `VERIFY_SKIP_RUST=1` to check the model only, `CARGO="cargo +1.93.1"` to choose the toolchain and `CARGO_BUILD_JOBS` to bound the build. Evidence (each TLC log, `summary.tsv`, `rust.log`, `source.log`) stays under the printed `target/verification/ports-mcp.*` directory. Read every TLC result, a pass or a counterexample, with pstack `/statechart`.

By default each config runs alone with one TLC worker. Set `VERIFY_TLC_JOBS=4` to share four workers across configs as CI does. With at least two slots, `FALSE.cfg` gets two workers because it explores the whole reachable state space. Each expected counterexample keeps one worker so the state count at the first violation stays reproducible. The exit code, invariant and exact distinct state count must match the same table in both modes.

## Shape

One module, two machines that share no variable, checked as a disjoint union: `Init` picks `part` ("ports" or "mcp") and only that machine's actions run. Every config therefore checks both machines; the distinct-state counts are the two spaces added, not multiplied. A behavior ends (`Terminated`) when the port machine has used `Steps` steps or the server has exited; any other state without a successor would be reported as a deadlock.

## What it promises

| Invariant | Promise | Harm if broken |
|---|---|---|
| `NoSharedReservation` | The registry never reserves one port twice, nor two ports for one service of a checkout. | Two checkouts' services are configured on one port; one cannot start, or a command reaches the other's. |
| `GivenIsReserved` | A checkout not shown to be gone (present, or out of reach) keeps every port it was given until its own compile, reassignment or purge changes it, whatever other checkouts do. | Another checkout takes a port this one's configuration and running services use. |
| `AssignedOutsideEphemeral` | An assigned (unpinned) port is never one outgoing connections may take. | A stopped service's port is held by a connection or its TIME_WAIT; it cannot start though nothing listens. |
| `ReassignMoves` | `compile --reassign-ports` and `up --reassign-ports` never give a service a port its checkout gave up in that operation: its own old port or any other service's, even once nothing holds it. | The reassign is a no-op, or moves one conflict onto another service; the next `up` hits the same conflict. |
| `OwnPinNeverConflicts` | A pinned port fails only for another checkout's (or another pin's) reservation, never for a port the same compile chose for one of the checkout's own services, nor one Stack gave one of them before the pin was configured. | Every compile of that checkout fails with a `port_conflict` naming itself. |
| `WorkerBound`, `WaitingBound`, `PendingBound` | At most MaxRunning calls hold a worker, MaxWaiting wait (one more is refused at once, retryable), MaxPending lines wait for the loop (the client's writes block past it). | A client makes the server create threads or hold memory without limit. |
| `OneCallPerCheckout` | One call at a time per checkout. | Two lifecycle calls race on one checkout. |
| `PerCheckoutOrder` | Calls on one checkout start in arrival order (items of a batch in their order), or never run (cancelled or dropped). | `up` then `exec` run as `exec` then `up`. |
| `WorkConserving` | While a worker is free and no signal came, every waiting call waits for its own busy checkout, never behind another checkout's. | One busy checkout stalls independent work on others. |
| `CancelledNeverRuns`, `CancelledNeverAnswered` | A cancel that finds its call waiting, or given a worker but before its tool, keeps the tool from running; a cancelled call gets no response. | A cancelled `up` starts services; a client gets a response it said it no longer wants. |
| `NoWorkerAfterSignal`, `NoToolAfterSignal` | Once a signal that ends the server came, no call gets a worker, and no call's tool begins (settled at the worker's admission point). | A call the server will not wait for starts services. |
| `BatchSettles` | A batch the loop read is settled exactly once by the time the server exits, its responses written once in an attempted write (a batch with nothing to send sends nothing, an output error is ignored; dropped and cancelled items owe nothing). For a normal exit: deferred termination may preempt `Exit` or reply delivery (see what is outside). | A client waits forever for a batch response. |
| `AcceptedAnswered` | Once input ends, with no signal at any point through the modeled exit, every accepted call that was not cancelled runs and is answered before the server exits. A signal can still arrive after input ends while workers drain (`Signal` is enabled until the loop has exited, `PortAndMcpContract.tla` about 604 and 664); `AcceptedAnswered` then promises nothing. | `echo calls | stack mcp` loses answers. |

## Action table: ports (src/ at the sync commit)

| Model action | Rust |
|---|---|
| `CompileRead(c, r, o)` | `runtime::compile::compile_checked` → `ports::assign` → `assign_outside` → `state::update_registry`. The model uses the read that decides the result (under the exclusive lock for any write); `o` is the order of the requests (the manifest's order of services), both orders for a checkout with a pin (`OrdersOf`) |
| `CompileWrite(c)` | `Registry::assign` and `state::update_registry`: `retain(!checkout_gone())` (`Pruned`), dropping the checkout's own when reassigning and otherwise its reservations on a port one of its services pins held by a service not pinned there (`GivenUpFirst`), then per request in order (`o`): a pin checked against every other reservation (`port_conflict`), else a reservation outside the ephemeral range reused, else `find_free` (in range, not ephemeral, not reserved, not `excluded` = the checkout's pins and, reassigning, the ports it gives up, and one `TcpListener::bind` accepts: `Listening`); `write_json` only on success; the lock released. The checkout renders what it got (`given`: `runtime::env::compose_env`) |
| `Up(c)` | `session::up_within`'s port step: each assigned port that accepts connections without this checkout's service behind it is a `port_conflict` (nothing starts); else every service starts on its rendered port |
| `UpReassign(c)` | `session::prepare::up_reassigning` on a `port_conflict` at `ports` naming no pinned port → `ports::reassign(state, root, services)` → `reassign_outside`: each service in turn (`Moves`, in `Order`) given `find_free` against the registry as it stands then and `excluded` = every port the services give up (`surrendered`); a `ports_exhausted` writes nothing (the action is disabled) → `up_within` again. The programs holding the old ports may exit meanwhile (`freed`) |
| `ConfigurePin` | the project adds `port = 1` for c2's web in `[override.services]` (read by its next compile) |
| `Down(c)`, `Purge(c)` | `down` (reservations kept), `down --purge` → `ports::release` |
| `Gc` | `gc` → `ports::release_gone(state, keep)`, `keep` = a session still recorded (`run[c] # NoPorts`) |
| `Unmount`, `Remount`, `Delete`, `Reap` | `checkout::presence` = `Unknown` (lookup refused, volume unmounted), `Present` again, `Absent`; the deleted checkout's supervisor confirming its services gone |
| `ForeignListen(p)`, `ForeignExit(p)` | other programs (up to two at once) |

`Gone(c)` means `checkout::presence` returned `Absent`. Writers hold `ports.lock` exclusively
through the read, assignment and atomic file replacement. On Unix, an unchanged plan can
return without taking that lock. Its open file keeps the inode alive. Stack checks that
the path still names that inode at the end of planning, or is still absent for a missing
registry. That check places the unchanged plan before or after a concurrent replacement.
A stale plan gets one retry from a new snapshot, then starts over under the lock.
A proposed change goes directly to the locked path.
Reports use `lookup` and `all` without taking the lock.

Each service in the port model stands for one reservation. Rust tests also cover a preset
with several reservations. The supervisor tracks one process by its primary port, while
each additional port has its own `<service>.<role>` key for conflict reporting and recovery.
The tests check that changing a role's port invalidates the old launch and that recovery
keeps a running prerequisite when the affected service has yet to start.

Rust tests pause a reader while a writer commits, then check that the reader uses the
replacement. Another test starts two writers from the same snapshot. The model covers
the resulting assignments and makes no claim about file-lock fairness.

## Action table: MCP (src/mcp/server.rs at the sync commit)

| Model action | Rust |
|---|---|
| `SendCall`, `SendBatch`, `SendCancel`, `Close` with `Room` | the client writing a line; `read_frames` takes `Credit` (at most `MAX_PENDING_FRAMES` lines read and not handled) before reading each, then `Event::End` after the last |
| `HandleLine` (call) | `Server::line` → `message` → `request("tools/call")`: refused with `BUSY` (-32000, retryable) when `waiting.len() + deferred.len() >= MAX_WAITING`, else `accept` resolves the checkout, stopping at a nearer queued or running `stack_init`, saves it in `Waiting.target`, then calls `admit`, which uses the saved root |
| `HandleLine` (batch) | `Server::batch`: a `Batch` owing one hold, then each item `expect`ed and dispatched in order (`ping` answered at once), then the hold released (`skip`); sent once nothing is owed and a response is in (`Batch::add`) |
| `HandleLine` (cancel) | `notifications/cancelled` → `Server::cancel`: an in-flight call's `Cancel` fires; a waiting one is removed and `skip`ped |
| `Admit` / `Scan` | `Server::admit`: once `stopping()`, `drop_waiting`; else oldest first while `running < MAX_RUNNING`, passing over a call whose checkout is `busy` (it keeps its place); `start` gives a worker (`running += 1`, `busy.insert`) |
| `Admission(i)` | the worker in `start` passes the accepted target to `call_at` only if `!cancel.is_cancelled() && !signalled()`; else no response, the batch owed nothing, `Ended` sends `Done` |
| `ToolEnd(i)` | the tool returns: `reply.ok`, or `reply.skip` when its `Cancel` fired (if the discarded result reports an unconfirmed session cleanup, first attempting one bounded best-effort stderr warning, unless deferred shutdown owns that report; nothing goes to the client); `Ended` sends `Done` |
| `Done(i)` | `Event::Done` → `Server::done` (`running -= 1`, `busy.remove`) → `admit`; also in `finish` |
| `HandleEnd` | `Event::End` → the loop breaks → `finish`: while `running > 0`, handle `Done` (admitting waiting calls as workers free) |
| `Signal`, `SeeSignal` | a signal passed on to a command (`process::passed_on`); the loop's check at its top and in `finish` → `drop_waiting` |
| `Exit` | `finish` returns once `running == 0`; `serve` returns. A normal exit only: termination by deferred shutdown, which may preempt it, is outside the model (below) |

`Done` events and lines arrive on one channel from different threads, so their relative order is arbitrary (the model lets the loop take either); lines keep their order and `End` comes after every line.

## Bounds and case distinctions

- Ports: checkouts c1 (db, web) and c2 (db, web pinned to port 1, from the start or once `ConfigurePin` adds it, so c2's services may hold port 1 when the pin comes), ports 1..5 with 5 in the ephemeral range, in half the worlds a reservation c1.db = 5 from before the range moved, and up to two foreign listeners (so two services of a checkout can conflict at once). `Steps = 5` commands and events per behavior (a compile's read counts, its write does not). `find_free`'s hash-seeded scan is any eligible port (over-approximation), so a compile's request order matters only with a pin: c2's compiles with its pin are checked in both orders. `up --reassign-ports` takes the programs that exit during it as gone before its first choice, which only adds choices. The pin's initial choice is made only in the port machine, so the MCP machine's states are not doubled.
- MCP: four calls, each on checkout A, B or none, the last two optionally in one batch with a ping, at most one cancel, a signal at any time; MaxRunning 2, MaxWaiting 2, MaxPending 1 for Rust's 16, 256, 16. Every rule compares a count with its bound, so these reach the same cases (at, below and past each bound); the Rust tests use the real constants. A and B are interchangeable: B is used only once A is.
- Symmetry and ordering cuts that lose no rule: calls are sent in id order; the batch holds the last two.

## Atomicity assumptions and what is outside

- A compile's read and write are separate steps (interleaving checked without the lock); the rest of a registry operation is one step under the lock. `find_free`'s bind check and the write are one step: another program binding a chosen port before the service starts makes `up` report `port_conflict` (`LIMIT-ReservedPortTaken`), never a shared port.
- `up`'s port check and its starts are one step: a program that binds the port in between makes the start fail (`start_failed`), not cross-talk.
- One registry per state directory: checkouts using different `STACK_STATE_DIR`s are not isolated from each other. `rekey` (`stack mv`) and reservations an earlier Stack made without a recorded mount (their presence is completed by observation, `checkout::Refresh`) are not modeled; `checkout::presence` itself is covered by its unit tests.
- MCP: the admission check and the tool's first step are not one atomic step (`LIMIT-SignalDuringTool`); a signal during a tool is passed on to the commands it runs. Roots deferral (`deferred`, `roots/list`) is not modeled: it holds calls ahead of `accept`, counts toward MAX_WAITING, and its cancel and drop paths are covered by the Rust tests. Duplicate request ids (a client protocol violation) are not modeled: a second call with an in-flight call's id would replace its `Cancel`. A tool that never returns keeps its checkout busy (fairness is only as good as tool deadlines).
- MCP: termination by deferred shutdown is not modeled; `Exit` (a normal return of `finish`) is the only way the model's server ends. When a signal arrives while one of Stack's non-passing provider commands and an eligible passing command are both live, the dispatcher defers the default action (`src/process.rs` about 3309-3450), and `signalled()` turns true. Once no eligible command is live, or the deadline passes, `finalize_deferred_shutdown` → `terminate_for_signal` re-raises the signal and falls back to `_exit(128 + signal)` (`src/process.rs` about 2753), without waiting for MCP. This may preempt `Exit` or reply delivery: a worker whose tool has returned may not have written its reply, so a batch already read can go unanswered. After `serve` returns, what can still happen is the termination itself: `finish` has already joined the workers (`src/mcp/server.rs` about 766), and `main` waits in `process::wait_for_deferred_shutdown` (`src/main.rs` about 487) until it comes. `docs/user/guarantees.md:148-163` describes this overlap (`stack_doctor` alongside `stack_exec`) and that Stack then terminates with the original signal. `AcceptedAnswered` requires no signal through the modeled exit (one that arrives after input ends, while workers drain, leaves it promising nothing); `BatchSettles` is the property whose exit assumption matters, and it holds where deferred termination does not preempt `Exit` or reply delivery. Decision pending: change the code, model the termination, or keep this as a stated gap. This came after the previous sync (`dec87ab`): 82b6bc07 and the 0.1.26 shutdown series.
- Not modeled, covered by Rust state machines: log cursors and `--follow` (below), `run`'s flag forwarding and `--project` spelling.

## Log cursors, --follow and CLI parsing (Rust state machines, not in the model)

`logs::tests::a_seeded_log_read_by_cursor_and_by_follow_returns_each_record_once_or_reports_its_gap` drives the real `fetch` (with the cursor passed back as the text a client keeps, `--tail` 1/2/3/7/100, `--grep`) and `--follow`'s per-poll read `logs::poll` against a seeded writer that lays records out as the supervisor does: each file headed with its generation, repeated lines, equal stamps, a record written in two parts, rotations (one and two between reads, half of them making the new file on the inode of the file they replace, so a cursor two rotations behind names it by device and inode; nothing keeps rotated files linked), a record cut at the end of a rotated file, and truncation by hand. Each read returns exactly the whole records after its cursor, in order, each once with its stamp, none split; stops after `--tail` lines with `more` exactly when whole records are left; and a record gone before it was read is gone only with the `gap` the read reports. `supervisor::tests` cover exact byte and record boundaries, `tail`'s window at a record boundary, an over-long record, recycled inodes deterministically (a new file as long as the cursor's offset, longer, holding the very same records, shorter; with headers and without), `v1` cursors, files cut by hand with and without their header, and the writer's headers (a new generation per file across rotation, kept across a restart, given to an empty file, a crash's leftover replaced). Cursors naming several services, one with no log yet, and positions in replaced or cut files: `cursors_naming_several_services_read_each_on_and_positions_in_lost_files_say_so`; parsing and refusal: `cursors_round_trip_and_refuse_anything_else`.

What a cursor read guarantees, and its limits:
- A cursor (`v2`) names its file by device, inode and generation (the 128 random bits in the header line every file Stack's writer makes begins with, written before the file is renamed into place), with the offset and a check of the record before it (FNV-1a of its length and first 64 bytes; a log file is only appended to, so it never changes). A file is the cursor's only if it shows all of that. A new file on a recycled inode has another generation: the read reports `rotated` and returns the oldest file kept from its start, whatever the new file's length or content. A file of the cursor's generation that is shorter, holds another record before the offset, or lost its header is `truncated` and read again from its start.
- Files an older Stack's supervisor wrote (one still running after an upgrade) have no header. Among them the record check alone decides: a recycled inode holding the very same record at the cursor's offset is taken for the cursor's file (records begin with their millisecond stamp, so that takes the same bytes at the same offset), and a headerless file shorter than the cursor is taken for it truncated (the rotated file is then not returned), as before generations. A cursor at offset 0 of an empty headerless file is accepted as is.
- A `v1` cursor (device, inode, offset: an older Stack gave it) shows nothing: its read returns the oldest file kept from its start with `rotated` (lines already read may come again), and gives back `v2`. Cursors stay opaque strings; a client that parses them is not supported.
- A file cut by hand to past its header and written past the cursor again with the same record before the offset cannot be told from one that grew; a cut while the cursor is in the rotated file is not seen. The state machine truncates only where a read can tell and reads at once.
- A read that ends at the end of the rotated file returns the start of the newer one (the same place), so a later rotation loses nothing and reports nothing; the state machine found the spurious `rotated` an end-of-file position got before.
- A cursor naming a service with no log yet reads that log's tail (at most `--tail` lines) once there is one; output before that tail is not returned.

CLI: `src/main.rs tests::run_gives_the_task_every_argument_after_its_name` (every argument after the task name is the task's, `--` right after it only a separator), `a_project_path_after_a_space_is_refused_with_the_spelling_that_works` and `a_directory_named_like_a_subcommand_is_never_taken_for_one` (`--project PATH` refused with its fix, never for a `-C` directory called like a subcommand); `tests/integration.rs fleet::ps_status_logs_and_down_act_on_a_projects_worktrees_or_a_label` for `logs --project[=PATH]` across worktrees.

## Faults (historical bugs) and expected results

`FALSE.cfg` passes every invariant (3,807,304 distinct states: 1,238,286 of the port machine and 2,569,018 of the MCP server). Each `TRUE-*.cfg` puts one bug back and must end with TLC exit 12 and the named violation; each `LIMIT-*.cfg` has no fault and shows what is not promised; each `WITNESS-*.cfg` has no fault and an invariant that denies a scenario a fix is about, so its violation shows the fixed model reaches that scenario (the fix's promise is not vacuous). `expected.tsv` pins every config's exit code, invariant and distinct-state count, and the runner fails on any difference.

| Config | Bug put back | Violation |
|---|---|---|
| `TRUE-PruneUnknown` | 93b56b0: a checkout whose presence cannot be shown (lookup refused, volume unmounted) is pruned as deleted | `GivenIsReserved` |
| `TRUE-KeepEphemeral` | 2d97f39: a reservation inside the ephemeral range (made before the range moved) is reused | `AssignedOutsideEphemeral` |
| `TRUE-PinUnchecked` | design guard (tests/integration/compile.rs `pinned_ports_cannot_collide_across_projects`): a pin is not checked against other checkouts' reservations | `NoSharedReservation` |
| `TRUE-NoRegistryLock` | design guard (`FileLock` on ports.lock since 65c8c13): compiles read and write the registry unlocked; one's write loses the other's | `GivenIsReserved` |
| `TRUE-ReassignForgetsOld` | eb73033 (found by this model): `compile --reassign-ports` chose again from the ports it gave up | `ReassignMoves` |
| `TRUE-AllocateOverOwnPin` | b664207 (found by the seeded registry state machine): an unpinned service before a pinned one could be given the pinned port | `OwnPinNeverConflicts` |
| `TRUE-PinKeepsOwnReservation` | be08a77 (found in review): an ordinary compile kept the automatic reservation of a service on a port another service of the checkout has since pinned, and refused the pin, in either order | `OwnPinNeverConflicts` |
| `TRUE-ReassignReusesSurrendered` | 811e574 (found in review): `up --reassign-ports` of several services excluded only the moving service's own old port, so once its program exited a later service could be given an earlier one's | `ReassignMoves` |
| `TRUE-ThreadPerCall` | fac91c6: every call got a thread at once | `WorkerBound` |
| `TRUE-UnboundedWaiting` | fac91c6: no limit on calls waiting | `WaitingBound` |
| `TRUE-UnboundedFrames` | 4fdfc4c: the reader read ahead without limit | `PendingBound` |
| `TRUE-HeadOfLineBlocking` | design guard (fac91c6): admission stops at the first call whose checkout is busy | `WorkConserving` |
| `TRUE-NewestFirst` | design guard (fac91c6): admission takes the newest waiting call first | `PerCheckoutOrder` |
| `TRUE-AdmitIgnoresSignal` | 4fdfc4c: only the loop's top checked for a signal; a call ending still started a waiting one | `NoWorkerAfterSignal` |
| `TRUE-WorkerSkipsCheck` | ad3b172: the worker called the tool without checking again, so a signal between `admit` and the tool still ran it | `NoToolAfterSignal` |
| `TRUE-DropLeavesBatchOwed` | 4fdfc4c: dropped calls were not settled in their batch, so it was never sent | `BatchSettles` |
| `TRUE-CancelMissesWaiting` | design guard (fac91c6): a waiting call cannot be cancelled | `CancelledNeverRuns` |
| `TRUE-EofDropsWaiting` | design guard (fac91c6): input ending drops calls still waiting | `AcceptedAnswered` |
| `LIMIT-ReservedPortTaken` | none: another program binds a reserved port (up refuses with `port_conflict`) | `ReservedPortsStayFree` |
| `LIMIT-SignalDuringTool` | none: a signal comes while a tool runs | `NoSignalWhileToolRuns` |
| `WITNESS-PinOverOwnReservation` | none: a compile succeeds pinning a port one of its own unpinned services held | `NoPinOverOwnReservation` |
| `WITNESS-SurrenderedPortFree` | none: `up --reassign-ports` moves two services while a port one gave up is free | `NoSurrenderedPortFree` |

## Rust regressions

`rust-tests.txt` lists them, grouped: the port registry (the seeded state machine over every registry operation, with a checkout out of reach and one deleted, a pin configured and removed over an initial history in which its own service holds the port, services in either order, and `up --reassign-ports` of two services; eight checkouts assigning at once through the real lock; the five fixes' tests; presence; the CLI's pin, deletion, conflict and `up --reassign-ports` paths), MCP admission (the bounds with the real constants, per-checkout turns and order, cancellation waiting and in flight, signals at each point including the worker seam, the reader's bound, input ending, batches, SIGTERM end to end), log cursors (recycled inodes, generations, `v1` cursors, the writer's headers) and `--follow`, and CLI parsing.

Each registry plan starts with an empty set of present checkouts. After observing
a path, the plan keeps all its reservations for that pass. It never shares evidence
of absence between records. The exclusive retry starts over. A checkout deleted
after the observation can keep its ports until the next pass, as before.

The queue and worker use the checkout fixed at acceptance. A pending init can
set the project boundary before a manifest exists. Rust tests cover successful, failed
and cancelled init calls and a symlink retargeted before admission. The model does not describe
filesystem changes within a checkout.

## Reading a result

A counterexample is a real bug only if each step can happen in the code. Replay it against the action tables, and as a test of the real function where you can. If a step cannot happen, the model is wrong: fix the model, never weaken an invariant. Real bugs found while writing this skill, each fixed with a failing-then-passing test in its own commit before the model: `compile --reassign-ports` returning the ports it gave up (`ReassignMoves`, eb73033); an unpinned service taking its checkout's pinned port (b664207, from the registry state machine); `more` reported for a record still being written (4142797, from the log state machine); a `-C` directory named like a subcommand taken for one by the `--project` check (479e1ab). Found in review and fixed the same way: a pin configured over a port its own checkout was given refused by an ordinary compile (be08a77); `up --reassign-ports` giving one service a port another gave up (811e574); a cursor two rotations behind taken for a new file on its recycled inode (8a173e7, which also stops a read at the end of the rotated file from reporting a gap one rotation later). Modeling errors found then: `UpReassign` was one atomic choice against a registry still holding every old port, and its history compared each new port with the service's own old one only, so it could not show the second bug; both now follow `reassign`'s sequence and the full surrendered set. Modeling errors found: `BatchSettles` first judged a batch the server never read (a signal stopped the loop first), so it now speaks of a batch the loop read.

## Coverage record

Covered files: `src/ports.rs` (`assign`, `assign_outside`, `find_free`, `reassign`, `reassign_outside`, `release`, `release_gone`), `src/state.rs` (`update_registry`), `src/runtime/compile.rs` (`compile_checked` port requests), `src/session/prepare.rs` (`up_reassigning`), `src/session.rs` (up's port step), `src/checkout.rs` (`gone`, `presence` as an input), `src/mcp/server.rs` (`read_frames`, `Credit`, `Server::line`, `batch`, `message`, `request`, `cancel`, `drop_waiting`, `accept`, `admit`, `done`, `start`, `finish`, `Batch`, `Reply`), and, through the Rust state machines only, `src/logs.rs` (`Cursor`, `fetch`, `one`, `after`, `fresh`, `poll`, `follow`), `src/supervisor.rs` (`read_after`, `kept`, `check_at`, `records_from`, `record_at`, `tail`, `log_start`, `open_log`'s header, `LogOut::open`), `src/main.rs` (`task_and_args`, `project_spelling`, `subcommand_in`).

The model was confirmed against these files at `dec87ab` (the last commit changing a covered file: a log file's generation drawn from `/dev/urandom`; 8a173e7 added generations and cursor checks; be08a77 and 811e574 changed `assign_outside` and `reassign`; 8c6f27f added `logs::poll`; eb73033, 479e1ab, b664207 and 4142797 are the earlier fixes above). Confirmed again at `5d35a152` (v0.1.28) for admission, cancellation and capacity, with termination by deferred shutdown recorded as outside the model (above). This re-confirmation read the changes to covered functions between `dec87ab` and `5d35a152` against the model; it did not re-audit unchanged code, sibling functions, exit paths in uncovered files or platform assumptions, except where noted (the deferred-shutdown exit, above). From `dec87ab` to `5d35a152`, `src/project.rs`, `src/session/prepare.rs` and up's port step did not change. Neither did `main.rs`'s `task_and_args`, `project_spelling` and `subcommand_in`. `src/ports.rs`, `src/checkout.rs`, `src/logs.rs` (`Cursor` parsing, `after`) and `supervisor.rs`'s `tail_within` changed only by Rust 1.88 lint rewrites (7f994c85). In `src/mcp/server.rs` only the worker's `start` changed (483f8a8c, 3b1fc36f). Suppose a cancelled call's tool returned a result reporting an unconfirmed session cleanup (`mcp::cancelled_unconfirmed_warning`), and no deferred signal shutdown has taken that report over (`Cancel::shutdown_owned_report`). The worker then attempts one warning on stderr before `reply.skip()`. It goes through `process::write_best_effort_stderr`: at most 500 ms, and dropped when another such write holds the slot or the writer thread cannot spawn (`src/process.rs` about 2940-2955). The client still gets no response, `skip` settles the batch as before, and `Ended` still sends `Done` after it. So `ToolEnd` and `Done` are as they were: the write can only delay `Done` by that bound, which no invariant counts. The other changes to the server are tests. If any covered function changes, recheck the action tables, the bounds, `expected.tsv` and the Rust list. Move the sync commit forward only after confirming that the model describes the new code and rerunning the check. Use `/maintain-formal-verification-skill` to reconcile intervening changes. If a config is intended to change, update its row in `expected.tsv` and say why in the commit.

On the cleanup branch at `042d4386`, the actions and bounds above still match the covered code at `5d35a152`. The intervening changes moved MCP and supervisor tests, removed unused session wrappers and changed the supervisor shutdown wait. They left the modeled port and MCP operations and the covered cursor and argument parsing paths intact. The execution change only schedules the exhaustive search across two workers. It changes no transition, bound, invariant or expected result.
