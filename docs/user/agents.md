# Coding agents

Give each agent a Git worktree. Stack shares installed releases across worktrees and
keeps service processes, ports and data separate. Use the CLI with `--json` or run
`stack mcp` to get the same operations and results over stdio.

## Connect over MCP

```sh
claude mcp add stack -- stack mcp     # Claude Code
codex mcp add stack -- stack mcp      # Codex
```

Any other MCP client: launch the command `stack` with the argument `mcp`.

**Pass an absolute `dir` on every project call.** One server can handle several worktrees.
It never uses its own working directory as the project. You can omit `dir` when the client
supports MCP roots and exposes exactly one: the server asks for `roots/list` after
`initialize` (and again on `notifications/roots/list_changed`) and uses that root. Otherwise a
call without `dir`, or with a relative one, fails with a `usage` error, and a `dir` that does
not exist with `dir_not_found`.

Like the CLI, the server finds the project from a subdirectory: when `dir` (or the one root)
holds no `stack.toml`, the nearest one above it is used, searching no higher than the Git
worktree root (or `$HOME` outside Git). When there is none, the call keeps `dir`, and tools that
need a project fail with `manifest_missing`, saying where the search went. `stack_exec` given a
subdirectory runs its command there, as `stack exec` does. `stack_init` never searches: it
writes `stack.toml` in exactly `dir`, so calling it in a subdirectory starts a new project
there. Every result carries the checkout it acted on as `project`, an absolute path: the
directory whose `stack.toml` was found. `stack_gc`, `stack_ps` and `stack_mv`
act machine-wide and need no `dir`, as does `stack_errors`; their `dir` is never searched.

On the default server, roots and `dir` select the checkout for each call. It runs as your user and can
reach every checkout Stack has records for: `stack_ps` lists them all, a fleet selection by
`labels` matches checkouts anywhere on the machine, and `stack_gc` and `stack_mv` act
machine-wide. One thing needs the server's consent: `stack_down` with `purge: true` and a
`labels` selection (without `project`), which would delete the data of matching checkouts
wherever they are, fails with `host_purge_disabled` and changes nothing unless the server was
started as `stack mcp --allow-host-purge`. Purging the checkout `dir` names, or every checkout of
its project (`project: true`), is unaffected, as is the CLI's `stack down --label K=V --purge`.

### Restrict checkout selection

Set `clean_env: true` on `stack_exec` or `stack_run` to
[limit inherited variables](commands.md#clean-command-environments). Setting it to false
cannot override a checkout's `[security] clean_env = true`.

Register `stack mcp --scope /absolute/path/to/checkout` to allow only that directory tree.
An explicit absolute `dir` wins. Without one, the server uses the single client root, or the
scope itself if there are no roots. Multiple roots need an explicit choice. If the roots
request fails, pass `dir` explicitly. Discovery stops at the scope or an earlier Git boundary.
Stack checks resolved paths, including links to `stack.toml` and `stack.lock`, and refuses
calls if the registered directory has been replaced. Unresolvable or out-of-scope paths
fail with `scope_denied`.

In either profile, scoped servers omit and refuse `stack_gc`, `stack_ps`, `stack_mv`, all
snapshot tools, `from_snapshot` on `stack_up`, `prepared` and `replace_stale` on
`stack_up` and `stack_run`, and fleet selectors on status, logs and down.
Snapshots are shared across worktrees. Scoped startup also skips automatic machine-wide
garbage collection. Session labels on `stack_up` still work. The server rejects
`--allow-host-purge` together with `--scope`.

This restriction applies to Stack's choice of checkout. It cannot sandbox user code,
prevent filesystem races during an operation, or confine the tools, tasks and bundles a
project runs. An agent allowed to call `stack_exec` can run any command as the server user.

### Available tools

| Tool | Does |
|---|---|
| `stack_status` | Checks every service now and renews the lease. Start here |
| `stack_up` | Compiles if needed, installs, starts and verifies services |
| `stack_run` | Runs a `[tasks.<name>]` once the services it declares check out |
| `stack_exec` | Runs any other command (an argv list) with the stack's tools and env |
| `stack_restart` | Restarts services after you edit code they loaded |
| `stack_logs` | Shows recent output of one service, or of every service; `grep`, `ignore_case` and `since` filter it; `cursor` (from a previous result, `""` to begin) returns only newer output, each line once with `timestamps` |
| `stack_down` | Stops the services and confirms everything is gone; not confirmed while a command you started still runs |
| `stack_ps` | Lists every checkout on the machine, its services and data size (liveness only) |
| `stack_mv` | After a checkout moved, carries its records and data to the new path (`from`, `to`) |
| `stack_inspect`, `stack_compile`, `stack_install`, `stack_renew`, `stack_gc`, `stack_doctor` | Same as the CLI commands |
| `stack_skill` | Returns the [agent skill](skills.md) a pinned tool ships (CLI: `stack skill <tool>`) |
| `stack_init` | Writes a starting `stack.toml` (`tools`, `services`, and `detect: true` to add what the checkout's files suggest), like `stack init` |
| `stack_snapshot_save`, `stack_snapshot_restore`, `stack_snapshot_list`, `stack_snapshot_rm` | Save a checkout's Postgres and Redis data and restore it in any checkout of the project, like `stack snapshot` ([service data](data.md)) |
| `stack_errors` | Lists every [error code](errors.md): its meaning, default hint, `retryable` and `next` (CLI: `stack errors`) |
| `stack_env` | The command environment with withheld settings and without managed passwords. Prefer `stack_exec`, which checks every time |

Each tool has a short description that says when to use it, a one-line description for every
argument whose name does not say it all, and the standard MCP annotations: a `title`, `readOnlyHint` for `stack_status`,
`stack_inspect`, `stack_logs`, `stack_skill`, `stack_doctor`, `stack_ps`, `stack_env`,
`stack_errors` and `stack_snapshot_list`, `destructiveHint` for `stack_up`, `stack_run`,
`stack_down`, `stack_gc`, `stack_snapshot_restore` and `stack_snapshot_rm`, and `idempotentHint` for those that are
safe to repeat (`stack_up`, `stack_down`, `stack_compile` and `stack_install` among them).

With `stack_init` and `detect: true`, read `data.warnings` and `data.images` as well as
`data.detected`. An image can suggest a preset and still list unsupported features. Check
`stack_doctor` after compiling and resolve version or service conflicts before running tests.

Definitions are kept short, since a client may put every one in its model's context; what a
result means is said once, in the server's instructions and on this page, not in every tool.
Clients that pay for each tool can register only the daily loop:

```sh
claude mcp add stack -- stack mcp --profile core
```

Without a scope, `--profile core` offers `stack_up`, `stack_status`, `stack_run`, `stack_exec`,
`stack_restart`, `stack_logs`, `stack_down` and `stack_ps`, without their `outputSchema`
(results are the same envelope). Any other tool is `unknown_tool` there, with a hint that it
needs the default `--profile full`.

The server also offers this page as the resource `stack://guide`, takes `logging/setLevel`
(it warns, for example, when a client's roots cannot be used), negotiates the protocol revision
the client asks for (2025-11-25, 2025-06-18, 2025-03-26 or 2024-11-05, else the newest), and
answers a malformed message or an unknown method with the standard JSON-RPC error. Batches are
accepted only in 2025-03-26, the one revision that has them.

## The loop

Start with a current `stack.lock`. If you just created the project or changed its tool
requests, run `stack compile` first (`stack_compile` in the full profile). `--up` installs
missing releases from the lock. It never updates the lock for you.

```sh
stack up --ttl 30m --timeout 5m          # start and verify; safe to repeat
stack run test                           # a task from stack.toml
stack restart api                        # after editing code a running service loaded
stack restart --changed                  # or: services whose `watch` files changed, and their dependents
stack exec --require-all -- <command>    # anything else
stack down                               # before you finish or remove the checkout
```

To save a round-trip, `stack exec --up -- <command>` starts the stack, and `stack run --up
<task>` the services the task needs, if the session is missing, stale or expired, one of those
services fails verification, or its init is pending or failed. If another command is still initializing this checkout, a `session_busy`
response means you can retry once it finishes. After `stack up --no-init`, omit `--up`
to keep skipping init.
Check `data.warnings` for stale init on required services even when the command passed.
Both `run` and `exec` also print the warning on stderr.
`stack exec --install` installs missing pinned tools instead of failing with
`tools_not_installed`. Over MCP these are `up`, `ttl` and `install` on `stack_exec` and
`stack_run`; what ran is listed under `prepared`. A session `--up` starts without a lease to
keep gets the project's `[session] default_ttl`, else a 30-minute TTL, so a one-shot call never
leaves services running forever; pass `--ttl` for a longer one.

A few things that are easy to get wrong:

- **Read connection details from the environment.** `DATABASE_URL`, `REDIS_URL`,
  `<NAME>_PORT` and, for your own services, `<NAME>_URL` (`http://127.0.0.1:<port>`) are set
  for every command. Ports differ per checkout, so never hardcode one. `status` and `up` list a
  verified service's variables and values under `endpoints` in its check.
- **Keep managed credentials out of transcripts.** With [authenticated endpoints](local-endpoints.md),
  `stack_env`, CLI JSON and reported endpoints contain password-free URLs. Shell exports
  read private credentials only when evaluated. Pass the command as an argv list and
  let the client read its environment. Stack masks exact generated passwords in both
  captured streams of `stack_exec` and `stack_run`, service logs and startup diagnostics.
  Code running as the server user can still read or transform secrets.
- **Declare `depends_on` for a service that holds connections to another**, such as an API to
  Postgres. Then a restart or recovery of Postgres restarts the API too; without it, the API
  keeps its dead connection while every check still passes.
- **`watch` does not reload anything.** When a file listed in a service's `watch` changes,
  `status`, `exec` and `run` tell you to run `stack restart <service>`. `up` leaves a service
  with unchanged configuration running, so it will not pick up your edit either.
- **Prefer `--ttl` to `--owner-pid N`.** A lease tied to the shell that ran `stack up` ends as
  soon as that shell exits. To tie it to the agent itself, use `--owner-pid ancestor:claude`
  (MCP `owner_ancestor: "claude"`): Stack uses its nearest ancestor process with that command
  name, and fails with `owner_not_found`, listing the ancestors, if there is none.
- **Leases are reported structured.** `status` and `up` return `lease` with `kind`,
  `ttl_secs`, `expires_at` and, for an owner, `owner_alive` (absent, with `owner_unknown`
  saying why, when Stack cannot tell whether the owner process still runs). `status`, `exec`, `run` and
  `renew` count as activity; `stack renew --ttl 1h` (MCP `ttl`) changes the TTL.
- **`down` is confirmed only once your commands are gone too.** A command you started with
  `exec` or `run` (a dev server, a watcher, something you backgrounded) keeps the checkout's
  `DATABASE_URL` and ports after the services stop. `stack down` stops the services anyway, but
  it never stops your commands: while one runs it fails `stop_unconfirmed`, and each such
  command is a detail with `"kind": "command"` (`pid`, `program`, `started_by`,
  `running_secs`). Branch on that: details with `kind: "command"` mean "end or wait for these
  commands, then run `stack down` again", and retrying sooner gives the same answer; details
  without a `kind` are service processes that did not stop, where a retry is the fix; a
  detail with `kind: "registry"` means Stack cannot read its record of your commands (the
  message names the file and the hint what to check).
  `"another_checkout": true` marks another checkout's process holding this checkout's token:
  look at that checkout. `started_by: "older stack"` is a command an older Stack started: wait
  for that call to finish or restart that session under this Stack. A `kind: "registry"` detail
  about a command "whose process was never recorded" clears with `stack down
  --forget-unrecorded` (MCP `forget_unrecorded`) once you have checked it no longer runs. `stack status` lists the commands Stack registered
  under `commands`. See [commands still
  running](commands.md#commands-still-running) for what can and cannot be found.
- **Port conflicts.** `stack up --reassign-ports` (MCP `reassign_ports`) moves this checkout's
  conflicting ports and continues. For a preset's additional port, `service` in the error
  and in `reassigned_ports` includes the role, such as `queue.monitor`. Moving it leaves
  the primary port alone. The other program keeps its port. If any conflict
  involves a pinned port, Stack omits `error.next`. Change the pin or free that port first.
- **Do not work around `artifact_mismatch`.** It means a download differs from what
  `stack.lock` records. Report it, and run `stack compile --update` only if the change is
  expected upstream.
- **`stack logs <service> --since-start`** shows only the current process's output.
  `stack logs --grep error -i` searches every service's output at once.
- **The CLI and MCP `dir` find the project from a subdirectory**, up to the Git worktree root.
  `exec` (and `stack_exec`) runs your command in the directory you called it from. Pass `-C`
  to select an exact directory. To start a nested project, use `stack -C <dir> init`
  or `stack_init` with `dir`. Plain `stack init` finds an existing parent project and
  refuses to create a second manifest.

## Reading results

There are three shapes, and the rest of this section is about the first:

- **A CLI command that returns a result** prints it, with `--json`, as one object on one line of stdout, ending
  in a newline, and the line counts only together with the exit code. The commands that print
  text (`--help`, `--version`, `hook`, `completions`, `errors --markdown`) do so with `--json` too.
- **`stack gc --watch --json`** prints a stream of such lines, one per pass, until it is stopped;
  read it line by line and keep every terminated line.
- **`stack mcp`** exchanges JSON-RPC messages on stdio whatever the flag; none of the framing
  below applies to it, and each tool call's result is its `structuredContent`.

The object is the same from the CLI and from MCP (as
`structuredContent`), and every tool's `outputSchema` (under the default `--profile full`) describes it (`ok`, then `data` or
`error` with `code`, `message`, `hint` and `details`). `ok` says whether Stack did what you asked, not whether your command
passed:

| Operation | Succeeded when |
|---|---|
| `exec`, `run` | `ok` is true and `data.exit_code` is 0 |
| `status` | `ok` is true, and `data.healthy` is true or `data.started` is false |
| anything else | `ok` is true |

```python
def succeeded(operation, envelope):
    """operation: a CLI subcommand or MCP tool name; envelope: read_result(stdout) below, or structuredContent."""
    if not envelope["ok"]:
        return False  # error.code, error.hint and operation-specific details say what to do
    operation = operation.removeprefix("stack_")
    if operation in ("exec", "run"):
        return envelope["data"]["exit_code"] == 0
    if operation == "status":
        # started false: nothing of the checkout runs (never started, or after `down`).
        return envelope["data"]["healthy"] or not envelope["data"].get("started", True)
    return True
```

From the CLI, what stdout holds is a result only as a whole line, read with the exit code. A
final line with no newline is the start of a result that was never finished, even when it
parses, so check the line before parsing it, and only then apply `succeeded`:

```python
import json

def read_result(stdout: bytes):
    """One `--json` call's stdout to its envelope, or None when no result was delivered."""
    if not stdout.endswith(b"\n") or stdout.count(b"\n") != 1:
        return None  # nothing, or an unterminated line: the exit code is all there is
    return json.loads(stdout)

def call_succeeded(operation, returncode: int, stdout: bytes):
    """Both halves: exit code 0 and a delivered result that passes. Returns (ok, envelope)."""
    envelope = read_result(stdout)  # kept on a non-zero exit too: error.code, data.exit_code
    return returncode == 0 and envelope is not None and succeeded(operation, envelope), envelope
```

Every envelope also answers the first check itself: **`passed`** is false when `ok` is false, when
`exec` or `run` exited non-zero or by a signal, and when `status` finds a service unhealthy
in a started checkout, so `envelope["passed"]` is the same test without the table. Beside it, `command` names the
operation (MCP tool names without `stack_`), `stack_version` the Stack release that answered,
`schema` the version of these shapes (currently `1`, raised only on an incompatible change)
and `duration_ms` how long the call took.

**Check `project` before using a result.** Once Stack resolves a checkout, both success
and error responses name its absolute path. Even when `exec` runs in a subdirectory,
`project` is the root. CLI fleet selections, machine-wide commands and errors before
discovery omit this field. For example, this command ran in the API checkout and exited 3.

```json
{"ok": true, "passed": false, "command": "exec", "stack_version": "0.2.0", "schema": 1,
 "project": "/work/api", "duration_ms": 412, "data": {"exit_code": 3, "signal": null, "stdout": "...", "stderr": "..."}}
```

- A command that exits 7 gives `ok: true` and `data.exit_code: 7`, and the CLI exits 7 too.
  `exit_code` is `null` when a signal ended the command; `data.signal` then names it, and the
  CLI exits 128 plus the signal (137 for SIGKILL), as a shell does.
- A `status` that finds a service down still gives `ok: true`, with `data.healthy: false` and
  `data.checks` saying which service and why: a sentence in `reason` and a stable
  [`reason_code`](commands.md#reason-codes) to branch on. The CLI exits 1.
- A `status` of a checkout with nothing started (no session, and nothing of it found running:
  never started, or after `down`) is not a failure: the CLI exits 0 and prints ``not started;
  run `stack up` `` (plus anything that would make `up` fail, such as a port another program
  holds), and `data.started` is false. `data.healthy` is false too, unless the checkout declares
  no services. It is a fine first look at a worktree. Registered commands still running appear
  in `data.commands`; anything else the second look finds (the last `down` was not confirmed, a
  process carrying the checkout's environment) in `data.found`, and either
  makes it `started`. That look is best effort: a process whose environment was hidden from the
  start (macOS's own binaries) is seen by neither `down` nor `status`, and a detached parent that
  exits mid-scan can hand off to a child the single pass misses. To know the services are up,
  read `data.started and data.healthy`, or skip the check and run `stack exec --up` or
  `--require-all`.
- After `stack run --up <task>` started only what that task needs, `data.healthy` is false: not
  everything is running, and `data.checks` gives the rest as `not_launched`. That is no failure
  of the task. To get what another task needs, use `stack run --up` (`up` on `stack_run`) for it.
- `ok: false` (MCP `isError: true`) means Stack could not do it. Act on `error.code` and
  `error.hint`. `error.details` carries the specifics. The CLI exits 70 (124 for
  `timed_out`); see [exit codes](commands.md#exit-codes).
- If the CLI cannot write the whole result line because the system refuses the write (the
  pipe's reader closed, a full non-blocking pipe, a descriptor not open for writing, a file at
  its size limit), it exits 70 where the call otherwise succeeded; a call that already failed
  keeps its own exit code. Stdout then holds nothing or an unterminated beginning of the line,
  never its newline, and nothing follows; a note on stderr says why when stderr can take it.
  The beginning can be the whole object without its newline, which parses and may say
  `ok: true`: a result counts only as a newline-terminated line together with the exit code,
  so discard an unterminated final line (`read_result` above). No result is not a failed
  operation: this 70 has no `error.code`, and the operation **may already have taken effect**.
  Check (`stack status --json`) before repeating a call that is not safe to repeat. A file size
  limit with `SIGXFSZ` at its default and unblocked ends Stack by that signal before any exit code. See
  [exit codes](commands.md#exit-codes).
- Every `error.code` is listed in [error codes](errors.md); `stack errors --json` (MCP
  `stack_errors`) returns the list. `error.retryable` says whether repeating the same call
  unchanged can succeed (`lock_busy`, `timed_out`) or something must change first
  (`no_session`, `lock_outdated`). An error raised without a hint of its own carries the
  code's default.
- Where the fix is unambiguous, `error.next` lists it as data, with this checkout's directory
  filled in: `{"command": ["stack", "-C", "/abs/app", "up"], "tool": "stack_up", "args":
  {"dir": "/abs/app"}}`. Run `command` from a shell, or call `tool` with `args` over MCP.
  `tool` is `null` for operations MCP does not serve (`setup`).
- A bad argument is `usage` with a hint, whether the parser or Stack itself rejected it (an
  unknown flag, `--ttl banana`, `--timeout 1ms`), and the CLI exits 2 for it.
- `exec` and `run` capture at most 64 KiB of each output stream and keep the end.
  `stdout_truncated` and `stderr_truncated` say whether anything was dropped, and
  `stdout_bytes` and `stderr_bytes` give each stream's full size.

## Run receipts

`stack run --json` and `stack_run` add `data.receipt`: what produced the result, and whether it
stayed the same while the command ran. When the run timed out, it is in
`error.details[0].receipt`. Plain `run` and `exec` do not make one.

```json
{"outcome": "code_changed",
 "changed": {"services": [], "configuration": false, "code": ["src/app.py"]},
 "task": "test", "run": "pytest -q", "args": ["-k", "login"],
 "tree": null, "environment": "3f1c…",
 "data": {"key": "9ab0…", "services": ["postgres"]}}
```

| `outcome` | Meaning | What to do |
|---|---|---|
| `passed` | Exit code 0, and nothing below changed | Use the result |
| `failed` | Any other end, and nothing below changed | Look for the cause in the code or the task |
| `environment_changed` | A service stopped, crashed, restarted or no longer verifies, or the configuration changed | Check `status`, then run the task again |
| `code_changed` | A file was edited, added or removed, and the environment stayed the same | Run the task again once the edits are done |
| `null` | Nothing changed that Stack saw, but Git did not list the code in time or failed | Treat the result as unconfirmed; check that `git status` works |

The last three do not say whether the command succeeded: `data.exit_code` and `passed` do, and
they mean what they always have. When both changed, `outcome` is `environment_changed` and
`changed` lists everything.

- **`tree`** is the Git tree the checkout would have if everything in it were committed,
  uncommitted and new files included. A clean checkout has the tree of its commit
  (`git rev-parse 'HEAD^{tree}'`). It is `null` when the code changed, outside Git, when Git did
  not answer, and in a repository with `core.filemode` or `core.symlinks` turned off.
- **`environment`** is a key of the locked configuration, with its tools and services.
- **`data`** has a `key` only for data that came from a [prepared build](data.md#prepared-databases),
  and is `null` for any other: start with `stack up --prepared` or `stack run --up --prepared` to
  get one. The key speaks only for the listed `services`, and only for what they were built from,
  not for later writes. A service without `init` is not listed. `data` becomes `null` when an init
  task runs afterwards and when another snapshot replaces the data of a listed service.
- **`changed.services`** covers the services that were verified when the command started,
  whether or not the task lists them. They are verified again when it ends, so one that failed
  and recovered in between without a restart is not seen. `changed.configuration` covers what
  the `environment` key does and the declaration of the task that ran.
- **`changed.code`** covers every file Git tracks or would add, in the whole repository and its
  submodules, and names at most 20 of them. An edit that was undone counts. Ignored files do
  not count, nor do other repositories inside this one. It is `null` outside Git, where code is
  not watched, and when `outcome` is `null`.

A task that writes files Git does not ignore, such as a formatter or a snapshot update, reports
`code_changed` whenever it writes one. If a generated file is not source, add it to `.gitignore`.

A receipt is a record of what Stack saw, not proof. Whoever can run the command can also
imitate its result, and Stack does not watch everything a command can depend on: a secret, a
remote service or a file outside the repository can change unnoticed.

Making a receipt never fails a run. It can delay the start by up to 5 seconds, and by about a
quarter of the time left before `--timeout` at most. With hundreds of thousands of files, going
through their list can add a few tenths of a second to that. It can delay the result by up to 5 seconds
for the code and the configuration, or for as long as the services take to verify if that is
longer: a slow identity probe gets the time it declares, also after `--timeout`.

To answer quickly in large repositories, Stack keeps what Git listed in a file named
`stack-receipt` in the worktree's own Git directory. Deleting it only makes the next run
slower, as does a change of an ignore file, of attributes or of Git's configuration.

## Timeouts

`exec` and `run` start the timeout when planning begins. Over MCP this happens after the
server admits the call and finds the checkout. Queue time and checkout discovery are excluded.
Waiting for the project lock, compiling and installing all come out of the command's share.
Stack checks the deadline again immediately before launch on the CLI (including `--json`)
and over MCP. A `timed_out` saying "nothing ran" means the requested command never started,
though preparation (`up: true`, `install: true`) may already have run. In that case there
is no command session to clean up.

Where [run slots](commands.md#run-slots) are on, a task first waits for one, at most as long as
its timeout, and the timeout then starts anew. `data.waited_ms` is that wait. To keep many agents
from starting their tests all at once, set `STACK_RUN_SLOTS` for each of them. Calls for the same
checkout over one MCP connection wait behind a `stack_run` that is waiting, as they do behind one that runs.

On the CLI, `--timeout` has no default. Over MCP the default is
600 seconds (10 minutes), giving an unattended call a default command budget subject to
the cooperative teardown limits in [guarantees](guarantees.md). `up` and `restart` default to
10 minutes everywhere. Over MCP, give either `timeout`, a duration like the CLI's (`"90s"`,
`"5m"`), or `timeout_secs`, a whole number of seconds, but not both. Timed, `--json` (even
without `--timeout`) and MCP commands start in a session of their own with no controlling
terminal (`/dev/tty` returns `ENXIO`). When a deadline passes after command start, Stack stops
the command and sweeps everything it started that is still in its session (see
[guarantees](guarantees.md)) and returns `timed_out` (CLI exit 124), with the output so far
and `cleanup` status (`confirmed`, `unverifiable`, or `still_running`) in
`error.details[0].cleanup` for captured timeouts (`--json` and MCP; plain CLI writes the
diagnostic to stderr best effort, and a closed stderr does not change exit 124); when cleanup
cannot be confirmed, the error says so instead of confirming session cleanup.

OCI registry requests, tool metadata checks and tool downloads have their own timeouts,
shortened by the enclosing call's deadline. Each metadata check or download shares its
timeout across redirects. Stack checks for cancellation before following each redirect.
A registry timeout can produce `oci_unreachable`, and a tool download timeout can produce
`store_failed`. Exit 124 and `timed_out` are reserved for the enclosing call's deadline.

When a host resolves to several addresses, Stack tries them in order and reserves time
for later addresses from the original TCP connection budget. If an attempt fails late,
the next address loses time first. It can get less time than a later address so that
the later one still has a chance to connect. A tight budget can leave some addresses
untried. Stack reserves at least 10 ms per address when time allows. With less than
10 ms left, the next socket attempt gets only the remaining time. Scheduling can
delay a result. Stack discards connections that finish at or after the shared deadline.

A runner that cancels Stack with SIGTERM (or SIGINT, SIGHUP, unless inherited as ignored)
cancels the command: Stack passes the signal on to the command's process group, begins a
10-second grace when the waiter observes the first forward, and triggers group cleanup at the
next wait check if a second signal comes or the grace expires. The exception is an untimed plain
`exec` or `run` attached to a terminal: the command stays in the terminal's foreground group and
gets the terminal's SIGINT and SIGHUP directly, Stack takes its default action on those, and a
SIGTERM sent to Stack alone (and any kill after the grace or a second SIGTERM) goes to the
command's leader process only. For timed, `--json` and MCP
runs, forwarding the signal also sweeps secondary process groups in the command's session even
if the wrapper exits promptly on the first signal (while leaving processes that completed
`setsid` before targeting running). Unconfirmed cleanup appears in one of two places: a
returned result (the command ended after the signal) carries `data.cleanup`, while a captured
command that fails after it started (`timed_out`, or `exec_failed` after spawn) carries it in
`error.details[0].cleanup`; plain CLI writes it to stderr best effort.
Untimed plain runs without a terminal forward the signal to the original process group
and clean it up. With `--json`, Stack still prints the result (`exit_code: null` and
`signal` when a signal ended the command).

`stack mcp` installs signal handling before reading its first request. Even an idle
server running as Linux PID 1 can receive SIGTERM after startup. Signals inherited as
ignored stay ignored.

If only user commands are active, the server starts no more commands, gives running
calls time to finish their replies and exits with `128 + signal`. The server shares a
cooperative 17-second shutdown budget across command cleanup and replies. If the
client stops reading, the server can exit with incomplete or missing replies.
If a Stack helper such as a Git check in `stack_doctor` is also running, the server waits
for user commands to clean up and terminates with the signal without waiting for replies.
If raising the signal returns (for example as Linux PID 1), Stack exits with `128 + signal`
without flushing stdio.

The clock starts at first signal dispatch or when the exit path first sees a pending
signal. Later signals do not extend it. Up to 500 ms of the budget is reserved for
best-effort stderr diagnostics. Stack attempts a generic warning if the registry stays
busy. The warning may be missing if time runs out or the writer cannot start.

MCP `notifications/cancelled`
sweeps the command's session when received before the retirement decision closes, has no JSON-RPC
response, and attempts a bounded best-effort stderr warning if cleanup was unconfirmed and
deferred signal shutdown did not take ownership of that command's report (at most one
cancelled-call stderr writer runs at a time; further warnings while it is occupied, or if its
writer thread cannot start, are dropped and counted internally and are not shown in CLI or MCP
results). Send SIGTERM, not SIGKILL: Stack cannot pass a
SIGKILL on.
A signal that comes while `up` or `restart` runs a service's `setup` cancels the start, even
when the setup handles it and exits 0: no further setup runs and nothing more is started. The
result is `cancelled` (CLI exit 128 plus the signal), and anything launched before stays
recorded for `stack status` and `stack down`. At any other point of `up` or `restart` the
signal ends Stack at once, as before; that launch record is kept too.

When `up` or `restart` sees that its deadline has passed, it starts no further group of
services and publishes no new start request. A request already sent can still finish.
During startup, `not_started` in the [timeout details](commands.md#up) names the services
this call did not request. Check `stack status` before retrying. Retrying `up` lets a slow
service finish. A service that will never become ready needs `stack down` before you try again.

## Long calls over MCP

One server runs calls for different checkouts concurrently. Calls for the same checkout
run in arrival order. A call's timeout excludes time queued behind other calls on that
server. Waiting for a project lock once the call runs counts against its timeout.
If two agents need to work independently, give them different worktrees. Separate clients
and CLI processes coordinate through Stack's filesystem locks.
The server can answer `ping` and `tools/list` while calls run.

Stack resolves `dir` when it queues a call. Changing a symlink in `dir` later leaves
the call assigned to the original checkout path. If a preceding
`stack_init` is creating a nearer manifest, the call waits for it and stays in that
project even if initialization fails or is cancelled. It cannot fall through to the
parent's services.

Up to 16 calls run at once. Another 256 can wait without holding a thread. When the queue
fills, new calls get JSON-RPC error `-32000` (`data.retryable: true`). Retry once some finish.

Closing input lets accepted calls finish without an overall shutdown deadline.
Cancelled calls receive no reply.
A shutdown signal drops calls that are still waiting, including a worker that sees the signal
before invoking its tool. The server tries to return the other responses in a batch.
See [Timeouts](#timeouts) for the limits on replies during shutdown.

Each message or batch fits on one line of up to 4 MiB. A longer line gets JSON-RPC error
`-32600` (`id: null`, `data.limit`) and the session continues. The server pauses reading
when 16 lines are waiting to be handled, so a faster writer may block.

- **Cancelling.** `notifications/cancelled` for a running call stops it the way its timeout
  would: its commands are killed with their process groups (and session for `stack_exec` /
  `stack_run`) and no JSON-RPC response is sent; if session cleanup was unconfirmed and deferred
  signal shutdown has not claimed reporting, Stack attempts a bounded best-effort warning on
  stderr. A cancelled `stack_up` or `stack_restart` leaves what a timed-out one leaves: anything it
  launched stays recorded, so `stack_status` shows it, `stack_down` stops it and a retried
  `stack_up` keeps waiting for it. A call cancelled while it waits for its turn never runs.
- **Progress.** A call whose request carries `_meta.progressToken` gets
  `notifications/progress` as each lifecycle step starts and ends (`compile`, `install`,
  `start`, `verify` and the rest of `steps`), and a heartbeat every 10 seconds while a step
  such as an install or a readiness wait takes long.

## MCP arguments

Each call is checked against the tool's `inputSchema` before anything runs. An unknown
argument (`secret` instead of `secrets`, `required` instead of `require`), a wrong type, a
missing required argument or a conflicting pair (`timeout` with `timeout_secs`) is a `usage` error, and the hint lists the
accepted names. `command` must be an argv list such as `["sh", "-c", "echo hi"]`; a string is
refused, not split. `null` counts as omitted.

Pass `prepared: true` to `stack_up` or to `stack_run` with `up: true` for
[prepared databases](data.md#prepared-databases). This requires declared inputs for every
init task and excludes secret grants to init tasks and services. It conflicts with
`no_init`, `reinit` and `from_snapshot`. A stale covered service gives `init_stale`
before the requested task runs. Use `stack_up` with `reinit: ["db"]` for a service
named `db` to keep its data and rerun init. With `prepared: true`, both tools accept
`replace_stale: true` to **discard local rows in all prepared databases of this checkout** if any
covered init is stale. Leave it off to keep local rows. A concurrent call that would
receive endpoints or change the launch during a build gets retryable `session_busy`.

`stack_up` takes `no_init`, `reinit` (a list of services) and `from_snapshot`, like the CLI's
`--no-init`, `--reinit` and `--from-snapshot` (see [service data](data.md)); `no_init` and
`reinit` cannot be given together. `stack_down` takes `purge: true`, like the CLI's
`--purge`. `stack_up` takes `labels` (an object of strings, like `--label K=V`). `stack_ps` takes `no_size`, `project` (`dir`'s project), `state`, `labels` and `worktrees`, like the CLI's `--no-size`, `--project`, `--state`, `--label` and `--worktrees`. `stack_status`, `stack_logs` and `stack_down` take `project` (every checkout of `dir`'s project) and `labels`, and `stack_status` also `all`: a [fleet selection](commands.md#fleet-selections), which needs no `dir` unless `project` is set. `stack_mv` takes `from` and `to`: absolute paths, or paths relative to
`dir` when it is given.

`stack_run` grants the task's declared `secrets` and requires the services in its `services`
list (every service when omitted, none for `[]`). It takes no `require` or extra secrets.
`stack_up` can also start services with their own declared grants. Both use the built-in
store first, then a pinned fnox for missing names.

`stack_exec` takes `secrets: ["KEY"]` for fnox keys only. A malformed name is
`invalid_secret`. If any requested key is in the built-in store, the whole ad-hoc grant
fails with `secret_unsupported`. There is no MCP tool to manage the store. Stack redacts
literal granted values in captured output and service logs. A process running as you
can still read the plaintext file directly. See [secrets](secrets.md).

See [what Stack guarantees](guarantees.md) for how services are verified and cleaned up.

[All docs](../README.md)
