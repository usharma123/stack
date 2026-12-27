<img src="https://raw.githubusercontent.com/usharma123/stack/main/assets/icon.svg" width="64" height="64" alt="">

# Stack

Stack runs a project's tools and services in each Git worktree. Two agents can run the
same test suite at once, each with its own Postgres database, ports and service processes.

Define the project in `stack.toml` or share a bundle through Git, a local path or an OCI
registry. Stack downloads pinned releases into a verified store shared across checkouts.
Each checkout gets its own supervisor. Stack checks which services belong to the checkout
before giving a command their addresses.

## Installation

```sh
npm install -g @ushawarma/stack
```

Install with Node.js 22.14+ on macOS 13+ or Linux (x64 or arm64). Stack runs without Node
after installation. For a standalone executable, see the [install guide](https://github.com/usharma123/stack/blob/main/docs/user/install.md).
The Postgres and Redis presets run Stack's own builds for macOS arm64 and Linux x64 or arm64 (glibc
2.28 or newer). Upgrading from 0.1? See the [0.2.0 release notes](https://github.com/usharma123/stack/blob/main/docs/releases/v0.2.0.md).

## Quick start

```toml
# stack.toml
[tools]
python = "3.13"

[services.postgres]
preset = "postgres"
version = "17"

[tasks.test]
run = "python -m unittest"
services = ["postgres"]
```

```sh
stack compile          # lock exact versions in stack.lock, assign this checkout's ports
stack up --ttl 30m     # install, start and verify the services
stack run test         # run a task once every service checks out
stack exec --require postgres -- psql -X -w -Atc 'select current_user'
stack down             # stop everything and confirm it is gone
```

Commit `stack.toml` and `stack.lock`. Connection details reach your app through the
environment (`DATABASE_URL`, `REDIS_URL`, `<NAME>_PORT`), so nothing hardcodes a port.

## For coding agents

Give each agent a worktree with the committed `stack.toml` and `stack.lock`. One call
starts the services the test task needs and runs it.

```sh
stack run --up --timeout 5m --json test
```

Put Stack's flags before the task name. Check the exit code and the
[JSON result](docs/user/agents.md#reading-results). `project` identifies the worktree.
The task runs only if its required services pass verification.

For MCP clients, start `stack mcp --profile core` and pass the worktree's absolute path
as `dir` on every project call. Use `stack mcp` for the full set of tools, including compile and
snapshots. See the [agent guide](https://github.com/usharma123/stack/blob/main/docs/user/agents.md).

## Some notes

Stack is early. Expect rough edges, and pin a version in CI. Postgres and Redis are the generally
available service presets (the `redis` preset runs Valkey 8, a Redis-compatible server).
CockroachDB, Mailpit, Meilisearch, NATS, Qdrant, SpiceDB and Temporal are
[experimental presets](https://github.com/usharma123/stack/blob/main/docs/user/bundles.md#services).
The defaults trust the local host.
For PostgreSQL and Valkey, [require passwords](https://github.com/usharma123/stack/blob/main/docs/user/local-endpoints.md) on loopback
(`local_endpoints = "auth"`) or on private Unix sockets with TCP disabled (`"uds"`).
Use `stack mcp --scope DIR` to restrict checkout selection and `exec --clean-env` or
`run --clean-env` to filter inherited variables. All code runs as your user.
See [SECURITY.md](https://github.com/usharma123/stack/blob/main/SECURITY.md).

Bundles are code you run: review them like any other dependency. Sessions with a `--ttl` are
cleaned up by `stack gc` or the next `stack up`. Nothing runs in the background unless you ask:
`stack setup --gc-agent` writes a launchd agent or systemd user unit that runs `stack gc --watch`,
and prints the command to load it.

Run Stack from anywhere inside a checkout; it finds the nearest `stack.toml`. `stack env`
loads the stack's environment into your shell or direnv, and `stack completions <shell>` prints
shell completions.

`stack secrets import .env` makes keys available across linked worktrees without copying
the file. [Grant names](https://github.com/usharma123/stack/blob/main/docs/user/secrets.md)
to individual tasks and services. The store is a private plaintext file outside the checkout.

## Documentation

Full docs live in [docs/](https://github.com/usharma123/stack/tree/main/docs).

- [Install and first run](https://github.com/usharma123/stack/blob/main/docs/user/install.md)
- [Coding agents: JSON output and MCP](https://github.com/usharma123/stack/blob/main/docs/user/agents.md)
- [Bundles and `stack.toml`](https://github.com/usharma123/stack/blob/main/docs/user/bundles.md)
- [Command reference](https://github.com/usharma123/stack/blob/main/docs/user/commands.md)
- [Worktrees and sandboxes](https://github.com/usharma123/stack/blob/main/docs/user/worktrees.md)
- [Service data: init tasks and snapshots](https://github.com/usharma123/stack/blob/main/docs/user/data.md)
- [Secrets](https://github.com/usharma123/stack/blob/main/docs/user/secrets.md)
- [What Stack guarantees](https://github.com/usharma123/stack/blob/main/docs/user/guarantees.md)

Building from source? Start at [docs/operations/development.md](https://github.com/usharma123/stack/blob/main/docs/operations/development.md).
