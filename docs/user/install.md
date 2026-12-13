# Install and first run

```sh
npm install -g @ushawarma/stack
stack doctor
```

Use Node.js 22.14+ for the npm install. The package includes native executables for macOS 13+
and Linux on x64 and arm64. The `stack` launcher uses `sh`, `readlink -f` and `uname` to select
and run one of them. Each invocation goes straight to that executable without starting Node.
Git bundles also need `git` and `tar` on `PATH`.

To put a standalone copy on a CI worker or in an agent's private bin directory, run this once
after installing the package.

```sh
stack-install-native "$HOME/.local/bin/stack"
"$HOME/.local/bin/stack" --version
```

The installer checks the binary against the package's SHA-256 and refuses to overwrite an
existing path. The copy runs without npm and stays at that version across npm upgrades. For
an upgrade, install to a new path and switch the worker to it.

Postgres and Redis are generally available. The [other service presets](bundles.md#services)
are experimental. The defaults trust the local host. PostgreSQL and Valkey can
[require passwords](local-endpoints.md) on loopback or on private Unix sockets. See
[scope and security model](guarantees.md#scope) before running Stack on a shared host.

Tools go into Stack's store, `$STACK_DATA_DIR/store` (by default
`~/.local/share/stack/store`), shared by every checkout on the machine. `stack install` (and
`stack up`, which installs what is missing) downloads each pinned release over HTTPS, checks its
size and SHA-256 against `stack.lock` before unpacking anything, and seals the unpacked entry
read-only before any command can use it. An entry is keyed by everything that shapes it (tool,
version, platform and the exact artifacts), so two checkouts pinning the same release share one
entry and different pins never collide. There is no setup step: `stack setup` without
`--gc-agent` only says so. Inside a project, [`stack doctor`](commands.md#doctor-and-setup)
checks the machine, the project configuration and detected requirements. It verifies installed
tools and presets against their manifests and reports any that still need `stack install`.
It also checks [declared secrets](secrets.md#diagnosis) against the built-in store and
uses the pinned fnox when needed.

### Platforms for services

The Postgres and Redis presets run Stack's own builds of PostgreSQL and
[Valkey](https://valkey.io), published as releases of
[`usharma123/stack-binaries`](https://github.com/usharma123/stack-binaries) with a SHA-256 beside
each archive. They are built for `macos-arm64`, `linux-x64` and `linux-arm64`; the Linux builds
need glibc 2.28 or newer (RHEL 8, Debian 10, Ubuntu 20.04 and later). There is no musl build, so
on Alpine and other musl distributions a stack with either preset cannot be installed.
The [experimental presets](bundles.md#services) come from their projects' own releases.
Mailpit, Qdrant and Temporal use static Linux binaries. Meilisearch needs glibc and its
minimum depends on the release. For example, Meilisearch 1.60.1 needs glibc 2.39 or newer.

### Hosted runners that start as root

PostgreSQL refuses to run as root, so a stack with a Postgres service fails `up` and `restart`
with `root_unsupported` before anything is downloaded. Create an unprivileged user that owns
the checkout and run Stack (and its stores) as that user:

```sh
useradd -m dev && chown -R dev /work/app
su dev -c 'cd /work/app && stack compile --locked && stack up'
```

`stack install` and tools-only commands work as root.

### Intel Macs

The default lock platforms leave out `macos-x64`; list it in `[lock] platforms` to lock it.
Stack's PostgreSQL and Valkey builds do not cover it yet, so `stack.lock` records them as having
no build there and `install` fails with `artifact_unlocked` on an Intel Mac. A tools-only stack
works wherever its tools publish an Intel build.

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
- `up` installs Python and Redis into the store, starts Redis and checks that it is this
  checkout's server. The `redis` preset runs Valkey 8, a Redis-compatible server; `7`, `8` and
  `latest` all select it (see [services](bundles.md#services)).
- `exec` runs a command with the stack's tools and environment. `--require redis` makes it
  refuse to run if Redis does not check out.
- `down` stops Redis and returns once the process is gone.

`--ttl 30m` puts a lease on the session. Once it expires, `stack gc` or the next `stack up`
stops the services for you.

## What to commit

Commit `stack.toml` and `stack.lock`. Everything else Stack writes in the checkout is specific to
the machine: `.stack/`, which holds a `.gitignore` of its own, so it never shows up in
`git status`. Stack never edits a `.gitignore` of yours. Files an older Stack generated under
`.config/` are removed by the next `stack compile` (see [upgrading from 0.1](#upgrading-from-01)).

## Upgrading from 0.1

Stack 0.2 installs and runs everything itself. In each project, run `stack compile` once: it
migrates `stack.lock` to version 4 and removes the configuration files an older Stack generated
under `.config/` (only files whose first line is Stack's own header; anything you wrote stays).
Review the diff and commit `stack.lock`. Until then `install`, `up`, `exec`, `run`, `status`
and `inspect` refuse the old lock with `lock_outdated`; `stack down` still stops services an
older Stack started. The [0.2.0 release notes](../releases/v0.2.0.md) list every step and every
change.

Next, [reuse a bundle](bundles.md), or set Stack up for [coding agents](agents.md).

[All docs](../README.md)
