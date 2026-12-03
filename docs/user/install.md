# Install and first run

```sh
npm install -g @ushawarma/stack
stack setup
stack doctor
```

The package carries prebuilt binaries for macOS 13+ and Linux (static, any distribution) on
x64 and arm64, and needs Node.js 22.14+. You also need `git` and `tar` on `PATH`, and `curl` for
a NATS, SpiceDB or Mailpit service (their readiness checks run it).

Postgres and Redis are the generally available service presets; CockroachDB, NATS, SpiceDB and
Mailpit are experimental, and services listen on loopback without authentication. See
[scope and security model](guarantees.md#scope) before running Stack on a shared host.

Stack installs everything through [mise](https://mise.jdx.dev). `stack setup` uses the mise on
your `PATH`; if there is none, or it does not run, it downloads the release Stack is tested
against (checked by SHA-256) into `~/.local/share/stack/bin`, where Stack finds it without a
`PATH` change. A mise found there is used only after one on your `PATH`, but once `stack setup`
installed it (`stack setup --force` always does) it comes first, for Stack and every command
Stack runs, so a broken or outdated mise elsewhere on `PATH` no longer wins; delete
`mise.first` beside it to go back to your own. `stack doctor` checks the machine and, inside a
project, that it compiles.

### Hosted runners that start as root

PostgreSQL refuses to run as root, so a stack with a Postgres service fails `up` and `restart`
with `root_unsupported` before anything is downloaded. Create an unprivileged user that owns
the checkout and run Stack (and its stores) as that user:

```sh
useradd -m dev && chown -R dev /work/app
su dev -c 'cd /work/app && stack setup && stack compile --locked && stack up'
```

`stack install` and tools-only commands work as root.

### Intel Macs

Services run under Stack's own supervisor, so a stack with services needs only its servers'
releases for the platform. The default lock platforms still leave out `macos-x64` (list it in
`[lock] platforms` to lock it).

## First run

In an empty directory, run `stack init --tool python=3.13 --service redis@7`, or create
`stack.toml` yourself:

```toml
[tools]
python = "3.13"

[services.redis]
preset = "redis"
version = "7"
```

Then:

```sh
stack compile
stack up --ttl 30m
stack exec --require redis -- python -c 'import os; print(os.environ["REDIS_URL"])'
stack status
stack down
```

- `compile` writes the exact versions to `stack.lock` and gives this checkout its own ports.
- `up` installs Python and Redis, starts Redis and checks that it is this checkout's server.
- `exec` runs a command with the stack's tools and environment. `--require redis` makes it
  refuse to run if Redis does not check out.
- `down` stops Redis and returns once the process is gone.

`--ttl 30m` puts a lease on the session. Once it expires, `stack gc` or the next `stack up`
stops the services for you.

## What to commit

Commit `stack.toml` and `stack.lock`. Everything else Stack writes is specific to the
machine: `.stack/`, and the `.config/mise/` files it generates. In a Git checkout Stack adds a
small `.gitignore` next to each of them, so they never show up in `git status`. Stack never
edits a `.gitignore` of yours, and leaves your other files in `.config/` alone.

Next, [reuse a bundle](bundles.md), or set Stack up for [coding agents](agents.md).

[All docs](../README.md)
