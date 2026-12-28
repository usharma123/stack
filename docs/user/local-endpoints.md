# Authenticated local endpoints

By default Stack starts PostgreSQL with trust authentication and Valkey without a
password on loopback. A process on the host can use those defaults without proving it
belongs to the checkout.

To require a password and keep both servers off TCP, put this in the project's
`stack.toml` and run `stack compile` and `stack up`.

```toml
[security]
local_endpoints = "uds"
clean_env = true

[services.postgres]
preset = "postgres"
version = "17"

[services.redis]
preset = "redis"
version = "8"
```

| `local_endpoints` | How clients connect |
|---|---|
| `"legacy"` (default) | The usual loopback listeners and connection settings |
| `"auth"` | Passwords on `127.0.0.1` only, no Unix listener |
| `"uds"` | Passwords on private Unix sockets only, no TCP listener |

`clean_env` is an independent [environment filter](commands.md#clean-command-environments).
A bundle cannot set either option. `stack inspect` shows which services the policy affects.
After changing modes, run `stack up` again. Returning to `legacy` removes the password
requirement for access to the same data.

## Supported services

Use `postgres` with PostgreSQL 17 or `redis` with Valkey 8.1 (including the existing
`version = "7"` alias). The authentication policy also accepts PostgreSQL 18, but
`stack compile` requires a [published Stack build](install.md#platforms-for-services)
for the requested major. Stack checks the resolved release too.

An authenticated project must use at least one of these presets. Other presets and
`ready_port` for a Unix-only preset are rejected. A custom `run` service may be present.
You are responsible for its own listeners and authentication.

Stack owns `DATABASE_URL` and the `PG*` keys for a managed PostgreSQL service, and
`REDIS_URL`, `REDIS_SOCKET`, `REDISCLI_*` and `VALKEYCLI_*` for a managed Valkey service.
An explicit `[env]` override of these names is an error, including a URL selecting another
database. Stack discards inherited routing options for these services before it supplies
the verified settings. To use an alias, assign it inside the task from the live environment,
for example `export APP_DB="$DATABASE_URL"`. Project `[env]` values are literal.

A custom service, its `setup`, and its readiness and identity probes receive managed
connections only for **direct** `depends_on` entries that passed verification. List each
database the service uses. A preset's readiness command can also use its own connection
during startup. The preset server itself needs no client password in its environment.
`exec` and `run` get the verified connections as usual. A task's `services` list controls
which checks must pass before it runs. It does not restrict what the command can read.

## Using the clients

Use the client's environment support. Never expand a password or a private URL into
a command argument. These examples use the service names in the example above.

```sh
stack exec --require postgres -- psql -X -w -Atc 'select current_user'

# Valkey over a Unix socket
stack exec --require redis -- sh -c 'redis-cli -s "$REDIS_SOCKET" ping'

# Valkey over authenticated TCP
stack exec --require redis -- sh -c 'redis-cli -h 127.0.0.1 -p "${REDIS_URL##*:}" ping'
```

- PostgreSQL uses role `postgres` and database `postgres`. Libpq reads `PGHOST`,
  `PGPORT`, `PGDATABASE`, `PGUSER` and `PGPASSWORD`. With Unix sockets, `PGHOST` is
  the private directory and `PGPORT` selects the socket name. The `DATABASE_URL`
  given to commands uses a percent-encoded `host` query parameter in that mode.
- Valkey uses its `default` user, which the private `REDIS_URL` names. `redis-cli` reads `REDISCLI_AUTH`. Use `-s` with
  `REDIS_SOCKET` for Unix sockets. Support for a `unix://` URL with credentials
  varies by driver. Prefer the driver's socket path and password options.
- A Unix service still reserves its number per checkout. `up`, `restart`, `down`,
  snapshots, `gc`, `mv` and `ps` leave unrelated TCP listeners at that number alone.
  A declared `ready_cmd` must use the actual socket. `ps` reports `uds: true` and
  makes no connection. Use `status` for an authenticated check.

`stack env --json`, MCP `stack_env` and the connection details in status reports omit
the managed passwords and use password-free URLs. The `unset` list names password
variables to clear. For a local shell, `eval "$(stack env --shell bash)"` loads passwords
using shell builtins that read private, generation-specific files. The script contains
paths, never literal passwords. Rerun the export after a restart. An old script cannot
retrieve a later password. Disable command tracing and keep the resulting environment
private. A shell, direnv and commands already running can retain old values after `down`.

## What is verified

Stack creates a new random password only for an actual server launch. A repeated `up`
keeps the credentials of healthy processes, even if a later service failed to start.
Restarting a database rotates its password and restarts its dependent services. The
supervisor records a digest of the private record for that process. A missing record,
unsafe permissions, stale process, changed port or socket, or failed authentication
leaves the service unverified. `stack restart <service>` renews its credentials. With
`--require` or `--require-all`, a failed check prevents the command from starting.

Stack connects directly, requires the expected authentication exchange, and checks
the server's data directory. It never falls back to a client executable for a managed
check, including the PostgreSQL encoding query. PostgreSQL must prove its SCRAM-SHA-256
server key. Valkey must accept `AUTH` before answering `CONFIG GET dir`. On TCP the
Valkey password reaches the listener **before** its data directory is checked. The TCP
connections use neither TLS nor channel binding. A replaced TCP listener is a risk.
Prefer `uds` when peer identity matters. On Linux and macOS, before sending credentials
Stack requires the Unix peer's user and PID to match the recorded service and checks
its process start identity. If peer information is unavailable the check fails.

## Files, logs and backups

The private `auth` directory under the checkout's supervisor contains passwords, access
rules and separate socket ownership records. Directories use mode `0700` and files
`0600`. Each Unix socket and its random parent directory use `0700`. Stack uses a short
private directory under the system temporary directory when its state path is too long
or unsuitable for a socket name. Keep the state directory and its ancestors protected
from other users. Stack refuses unsafe paths.

After a confirmed stop, Stack removes the retired generation's live credentials and
socket directory. Cleanup checks ownership and refuses unexpected entries. Investigate
a cleanup error and retry `down`. PostgreSQL stores a salted verifier in its role catalog
and may also write it to WAL. **Protect physical snapshots, moved data and backups**.
An authenticated launch installs and verifies a fresh verifier before opening a listener,
including on a restored cluster. A copy of the cluster alone does not carry the active
Stack access policy. Starting it outside Stack can allow trust authentication.

When Stack supplies a managed connection, it filters the exact generated password from
stdout and stderr, including terminal transcripts. Plain `exec` and `run` stream both
outputs through pipes. A program that tests whether its output is a terminal may change
buffering or disable colors and prompts. An untimed plain command keeps its usual stdin
and foreground process group.

Stack also filters both service streams before it splits, truncates or stores records.
This covers failed starts, old log cursors and later reads after `down`. Authenticated
sessions write private logs. Stack does not scrub pre-existing log contents, transformations
or fragments of a value, application files, or direct writes to `/dev/tty`. Treat those as
sensitive.

These settings reduce accidental cross-checkout access. A process running as your user
can still read private files and run the same commands. Review bundles, tasks and probes,
and use separate OS accounts or a sandbox for untrusted code.

[All docs](../README.md)
