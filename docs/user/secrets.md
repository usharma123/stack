# Secret grants

Import a dotenv file once and use the same keys in every linked Git worktree. Stack stores
the values **in plaintext outside the checkout** and puts only the requested keys in each
service or task's environment. You can also keep some or all of your keys in
[fnox](https://github.com/jdx/fnox).

## Store values

Run these commands in a project with a `stack.toml`. You can populate the store before
compiling the project or installing any tools.

```sh
stack secrets import .env
stack secrets list
printf '%s' "$VALUE" | stack secrets set API_KEY
stack secrets rm OLD_KEY
```

- `import PATH` adds or updates every key in the file. Other stored keys stay as they were.
  Relative input paths start in your current directory, even with `-C`. Use `import -` to
  read a pipe or redirected file. Stack leaves the source file alone. If the file was in
  your checkout, move it somewhere private once you've verified the import.
- `set NAME` reads one value from stdin and strips one final LF or CRLF. A password manager
  can write directly to the pipe. Stack accepts no value argument, and both `set` and
  `import -` refuse a terminal. Neither prompts or changes terminal settings.
- `list` shows the names in sorted order. `rm NAME` removes one key from the built-in store.
  A subsequent grant can resolve that name through fnox if configured.
- These management commands never print values, including in errors and `--json` results.
  `import` reports the names and counts added, updated and unchanged. `set` reports the key
  and its change. A key name is public, so don't put a value in a name.

### Dotenv format and limits

Each entry is `KEY=value` with an optional `export ` prefix. Stack accepts UTF-8 with an
optional byte-order mark, LF or CRLF line endings, blank lines and `#` comments. An unquoted
value loses surrounding spaces and tabs. A `#` preceded by a space or tab starts a comment,
so `TAG=#blue` keeps the hash. Quoted values can span lines. Single quotes are literal.
Double quotes accept `\n`, `\r`, `\t`, `\\` and `\"`. Nothing expands `$VAR` or runs shell code.

An import either applies in full or fails without changing any keys. Duplicate names, empty
values, invalid names, broken quotes or escapes, bare carriage returns in the file, invalid
UTF-8 and NUL bytes are errors. Each value, including stdin to `set`, may contain at most
**64 KiB** of UTF-8. A project can hold **1,000 keys**. Both the input file and the resulting
JSON store must fit in **1 MiB**. Escaping and formatting count toward the JSON limit.

## Grant names

In `stack.toml` or a bundle, declare names in the service or task that needs them.

```toml
[services.api]
run = "./bin/api"
secrets = ["API_KEY"]

[tasks.deploy]
run = "./bin/deploy"
services = []
secrets = ["DEPLOY_KEY", "SENTRY_DSN"]
```

```sh
stack compile
stack up
stack run deploy
stack exec --secret API_KEY -- ./bin/check-api
```

The API gets `API_KEY`. The deploy task gets `DEPLOY_KEY` and `SENTRY_DSN`. Stack grants
nothing from the store to a plain `stack exec`, `stack env`, a service's `setup`, readiness
check or identity probe. Repeat `--secret KEY` to grant several keys to one CLI command.
`stack run` accepts only the task's declarations. A service keeps the values it started
with. After rotating or removing one, run `stack restart api` to apply a fresh grant.
Restarting a service also restarts its dependents.

Over MCP, `stack_run` can use the task's declared grants and `stack_up` can start services
with their declared grants. An ad-hoc `stack_exec` can request fnox keys through
`secrets: ["KEY"]`. If **any** requested key is in the built-in store, Stack refuses the
whole request with `secret_unsupported` before asking fnox. There is no MCP tool to manage
the store. Review the declarations and the code behind them before running a new worktree
or bundle. See [Boundary](#boundary).

### Rules for names

- Use `[A-Z_][A-Z0-9_]*` and list each key only once. Stack reserves `PATH` and names starting
  with `STACK_` or `PG` even when storing a value.
- Grants cannot replace `[env]` keys, `UV_PYTHON` or `UV_PYTHON_PREFERENCE` when Python is
  pinned, or any variable the planned environment sets or withholds. `PORT` is also reserved
  on a service.
- Every service reserves `<NAME>_HOST`, `<NAME>_PORT` and `<NAME>_URL` even for tasks with
  `services = []`. A preset reserves **all** its [exports](commands.md#endpoints), including
  auxiliary ports and keys such as `SPICEDB_PRESHARED_KEY`. A `nats` service named `events`
  reserves `NATS_URL`, `NATS_MONITOR_PORT` and `NATS_MONITORING_URL` alongside `EVENTS_HOST`,
  `EVENTS_PORT` and `EVENTS_URL`.
  A `mailpit` service named `inbox` reserves `SMTP_URL`, `SMTP_HOST`, `SMTP_PORT`,
  `MAILPIT_URL` and `MAILPIT_HTTP_PORT` alongside the `INBOX_*` aliases.
  [Authenticated Valkey](local-endpoints.md) also reserves `REDIS_SOCKET`,
  `REDISCLI_*` and `VALKEYCLI_*`, even before the service starts.

## How values are resolved

The built-in store wins per key. With no matching entry, Stack can ask the fnox release
pinned by `stack.lock`. An unreadable or invalid store fails the grant. Stack never bypasses
a damaged store by switching to fnox.

To use the fallback, pin fnox in `[tools]`, for example `fnox = "1.39.0"`, and configure
your providers in `fnox.toml`. To try the deploy task above with fake values, place this
`fnox.toml` beside `stack.toml` in a test project. The plain provider stores values in the
file itself, so use it only for testing.

```toml
[providers.plain]
type = "plain"

[secrets]
DEPLOY_KEY = { provider = "plain", value = "fake-deploy-key-0001" }
SENTRY_DSN = { provider = "plain", value = "https://fake@example.invalid/1" }
```

Stack installs and validates pinned tools by its usual rules even if all the requested
keys are stored locally. It runs the pinned fnox executable directly when a grant needs it.
It first runs `fnox env --json --describe` and then
`fnox env --json --keys <missing-names>`. Each non-interactive request has a 30-second
limit and a 64 KiB output limit. Stack refuses files, leases and keys that cannot be
injected into an environment. It never forwards the provider's output or diagnostic text.
Neither invocation receives Stack's generated database passwords or URLs containing them.
A removal requested by fnox cannot remove any granted or protected key.
If the command's deadline comes first, it shortens the 30-second limit. At the
deadline Stack tries to stop fnox and its process group. The error tells you if
fnox was still running at the last check or if Stack could not confirm that it stopped.

Stack validates the entire grant before launching the process. It checks replacement grants
before stopping healthy services for a restart. A service receives values over a one-use
local socket at launch. The supervisor records names and a temporary socket path. It never
records the values. If the grant expires or cannot be delivered, the service stays stopped.
Run `stack up` again to resolve a new grant.

## Storage and recovery

The file is `<state>/secrets/<project-key>.json`. Stack uses `STACK_STATE_DIR`, then
`$XDG_STATE_HOME/stack`, then `~/.local/state/stack`. The `secrets` directory must be owned
by you with mode `0700`. The store, lock and temporary files must be regular single-link
files owned by you with mode `0600`. Stack refuses symlinks at those entries and extended
ACLs on macOS. On Linux the group mode bits also restrict the POSIX ACL mask.

The project key is derived from the Git common directory and the project subdirectory.
Separate clones and separate projects in a monorepo have separate stores. Outside Git the
key uses the checkout's canonical path. Moving the common directory or a standalone project
changes the key. Re-import from a trusted source at the new location. `stack mv` doesn't
migrate secrets. Neither `stack down --purge` nor garbage collection removes the store.

Keep the state directory outside all projects, worktrees and Git directories. Stack checks
the filesystem and the repository's linked-worktree inventory directly. If it cannot verify
placement or the store, fix the location, Git metadata or permissions before retrying.
Inspect ownership and contents before tightening permissions on an unexpected file.

Writers lock the project store, sync a private staging file, replace the committed file by
rename, then sync the directories. A crash can leave a private staging file. A subsequent
write on the same lock discards it. If the rename succeeded but directory sync failed, the
new contents may already be visible. Retry the command to sync again. Retrying a removal
that already took effect reports `secret_missing` after syncing.

## Redaction in captured output

Stack replaces literal granted values with `[redacted:KEY]` or a generic marker in service
logs and output captured by `exec --json`, `run --json`, MCP and init tasks. It matches the
byte stream before splitting log records or limiting command output. Values split across
reads, overlapping values and output captured on timeout are covered. For a service with
grants, Stack withholds failing readiness and identity probe output because a response
might contain an older value.

Captured grants, including service grants, require at least **8 bytes** per value. Stack
also refuses values its own markers or output formatting could reproduce. Results may
include the granted names under `secrets`.

## Boundary

- **Any process running as you can read the plaintext store.** Grants limit what Stack
  injects. They do not sandbox an agent, a bundle, a command, or its children. A program
  can open the file or invoke a provider itself. Use a separate account or isolated
  environment for code you don't trust.
- **Only literal granted values are covered.** A program can encode a value, split it across
  separate streams, save it to a file, or print an ungranted value. Plain `run` and `exec` without `--json`
  can show granted values. Stack still filters passwords supplied by
  [managed endpoints](local-endpoints.md) from stdout and stderr.
- Stack withholds inherited variables named by project grants from other tasks, services,
  commands and probes. Other inherited variables can still reach children and the
  supervisor's service specification. Keep unrelated secrets out of the invoking shell.
  Use [clean environments](commands.md#clean-command-environments) to limit inheritance.
  Managed client variables come from the current checkout's verified endpoints.
- fnox selects its configuration, including global settings and `FNOX_*` variables. It and
  its providers may retain their own state or open an operating-system dialog. For file
  secrets, leases or a whole profile, `stack exec -- fnox exec -- <command>` uses fnox's own
  rules. Stack cannot redact values it did not grant.

## Diagnosis

`stack doctor` checks the built-in store against declared names. If a pinned fnox is needed,
it checks the installed entry and asks only for a description. It never requests values
from fnox or prints stored values.

| Error | What to check |
|---|---|
| `invalid_secret` | Malformed, duplicate or protected name, or an unpinned fnox declaration |
| `secret_import_invalid` | The reported input line, encoding, value size or store limits |
| `secret_store_invalid` | Location, Git metadata, owner, permissions, links, file format or project scope |
| `secret_missing` | A missing key on removal or a grant neither source can supply |
| `secret_unavailable` | The pinned provider, its installation, timeout or response format |
| `secret_unsupported` | An ad-hoc MCP store request, file, lease or value unsafe to capture |

[All docs](../README.md)
