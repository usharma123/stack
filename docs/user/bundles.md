# Bundles and project configuration

A bundle is a git repo with a `bundle.toml` and whatever files it needs:

```toml
# bundle.toml
[bundle]
name = "pybase"
version = "1.0.0"

[tools]
python = "3.13"       # a request; stack.lock records the exact release (e.g. 3.13.16)
uv = "0.12.23"

[services.postgres]
preset = "postgres"
version = "17"

[tasks.seed]
run = "psql -X -w -f {{bundle_dir}}/fixtures/seed.sql"
services = ["postgres"]

[paths]
bin = ["bin"]          # bundle-shipped CLIs go on PATH
```

A project uses bundles from git, an OCI registry, or a local path in `stack.toml` (or defines
everything itself; `[[use]]` is optional):

```toml
[[use]]
bundle = "git+https://github.com/acme/pybase?ref=v1"

[[use]]
bundle = "oci:ghcr.io/acme/obs:2.0.0"

[[use]]
bundle = "git+https://github.com/acme/bundles?ref=v3&dir=node"   # a bundle in a subdirectory

[[use]]
bundle = "path:../bundles/team"   # a local directory, relative to this stack.toml

[tasks.test]
run = "uv sync -q && uv run pytest -q"
services = ["postgres", "redis"]

[override.env]
LOG_LEVEL = "warn"     # both bundles set LOG_LEVEL; the project must choose
```

A local path needs the `path:` prefix; a bare `../bundles/team` fails with `source_invalid`.
`stack.lock` records a local bundle's content hash, so after editing it run `stack compile`:
`compile --locked` reports `lock_outdated` until you do.

A bundle holds only regular files and directories, with UTF-8 names. Every transport (git, OCI,
local path) refuses a symbolic link, socket or other special file anywhere in the bundle with
`bundle_invalid`, rather than leave content readable through the bundle that its content hash
does not cover; replace a link with a copy of what it points to. `.git` and `.stack` are never
bundle content: they are not hashed or published, and an OCI layer containing them is refused.
They are recognised however a case-insensitive filesystem (macOS) would spell them, on every
platform: `.Git`, `.GIT` and `.Stack` are the same directories there, so a repository's metadata
or Stack's own state is never hashed or published under another spelling (Unicode letters that
fold to these and the code points HFS+ ignores in names are folded too, as Git does).

If a local path bundle previously hashed one of those names, run `stack compile` to record the
new hash. If a Git bundle reports `content_hash_mismatch` after this change, remove its
`[[bundle]]` entry from `stack.lock` and run `stack compile` to record the hash again.
An OCI artifact whose layer contains one of these names must be republished with that content
removed. Keep the existing lock while waiting for a replacement. Once it is available, change
the bundle reference to the corrected tag or digest and run `stack compile`. If the publisher
reused the existing tag, run `stack compile --update` to resolve it again. Clearing the cache or
removing the lock entry alone leaves the old artifact invalid.
Each `paths.bin` entry must be a relative path to a real directory inside the bundle: `..`,
absolute paths, symbolic links along the way, `.git` and `.stack` (under any spelling) are
`bundle_invalid`, and a directory that does not exist is `missing_path`.

A compile parses the very `bundle.toml` bytes its content hash covered, so the manifest it uses
is the one `stack.lock` records, even if the file changes while it runs. The other files of a
bundle (its tools, scripts and service commands) are read when they are used, from the cache or
the local directory: Stack hashes them at compile time and does not keep an immutable copy, so a
local path bundle edited afterwards, or a cache changed by another process running as you, is
seen as it is then, until the next compile hashes it again.

```sh
stack compile                          # resolve, lock exact releases in stack.lock, assign ports
stack up --ttl 30m                     # start services, verify each is *this* instance, record a session
stack run test                         # the [tasks.test] command, once the services verify
stack exec --require postgres -- psql  # any other command
stack down                             # succeeds only once the processes are confirmed gone
```

A task's `services` names the services that must verify before `stack run` starts it; each must
be one the stack defines (`unknown_service` otherwise). Omitted, every service must verify;
`services = []`, none; a list, exactly those, without their `depends_on`. Any other service that
is not verified has its endpoints withheld from the task, as `stack exec --require` withholds
them. A layer that omits `services` and one that sets `services = []` define different tasks, so
they conflict until `[override.tasks.<name>]` decides.

A task's optional `inputs = ["migrations/**", "seed.sql"]` tracks checkout files for
[init and snapshot freshness](data.md#tracking-migrations-and-seed-files). Paths are
relative to the checkout root, including for a task declared in a bundle.

A task or service can list `secrets = ["API_KEY"]`. Put only names in the bundle. Stack
grants them to that task or service from the project's private store, with an optional
pinned fnox for missing keys. It rejects names that conflict with service endpoints,
`[env]` or reserved variables. Review grants before using a bundle because linked worktrees
share the same stored values. See [secret grants](secrets.md).

`[env]` values are literal text. Only `{{bundle_dir}}` (in a bundle) and `{{project_root}}` (the
checkout's root) are expanded; any other `{{`, `{%` or `{#` fails `stack compile` with
`manifest_invalid`, and `$` is passed through as written, not expanded. Set a value that needs
the shell in a task instead. `STACK_SESSION` and `STACK_COMMAND_MARK` are Stack's own and are
refused in `[env]` (`invalid_env`).

## Names in a bundle

In `bundle.toml`, names must contain a non-whitespace character and have at most 200 Unicode
characters (scalar values) after TOML decoding. Spaces, punctuation and non-ASCII text keep
their spelling. For example, `[services."Base de données"]` and `[tasks."seed:テスト"]` are
valid. Control characters (including tabs, newlines and escape), Unicode line and paragraph
separators and bidirectional formatting controls are refused, even when written as TOML escapes.

This applies to `bundle.name`, the keys in `[tools]`, `[env]`, `[services]` and `[tasks]`, service
`preset`, `depends_on` and `init` names, and task `services` and `secrets` names. Individual fields
keep their other rules, such as one path component per service name and upper-case variable
names for secrets. Commands, descriptions and environment values can still span lines.

Stack checks these names when publishing and when loading a Git, OCI or local bundle, before
applying project overrides. A violation is `bundle_invalid`. Rename the offending entry and
update references to it. The rule leaves names in the project's own `stack.toml` unchanged.

## Services

A service is a preset or a command of your own. Stack's supervisor runs both, one per checkout (see
[worktrees](worktrees.md#services-and-the-supervisor)), from releases Stack installs in its
store.

| Preset | Server | Where its builds come from |
|---|---|---|
| `postgres` | PostgreSQL | Stack's own builds, from [`usharma123/stack-binaries`](https://github.com/usharma123/stack-binaries) |
| `redis` | Valkey 8.1 | Stack's own builds, from `usharma123/stack-binaries` |
| `cockroachdb` | CockroachDB | CockroachDB's releases |
| `mailpit` | Mailpit SMTP inbox, web UI and API | [Mailpit releases](https://github.com/axllent/mailpit/releases) |
| `meilisearch` | Meilisearch search engine | [Meilisearch releases](https://github.com/meilisearch/meilisearch/releases) |
| `nats` | NATS server | NATS's GitHub releases |
| `qdrant` | Qdrant vector database | [Qdrant releases](https://github.com/qdrant/qdrant/releases) |
| `spicedb` | SpiceDB | SpiceDB's GitHub releases |
| `temporal` | Temporal CLI's development server | [Temporal CLI releases](https://github.com/temporalio/cli/releases) |

For a local test inbox, run `stack init --service mail=mailpit` in a new project, or add
the following to `stack.toml`. Run `stack compile` and `stack up`, point your app at
`SMTP_URL` and open the `MAILPIT_URL` printed by `stack status`.

```toml
[services.mail]
preset = "mailpit"
version = "1.35.0"
```

Mailpit, Meilisearch, Qdrant and Temporal use stable numeric releases. You can omit `version`,
use `latest` or a numeric prefix such as `1.35`, or pin `major.minor.patch`. The Temporal
version selects the CLI release, which bundles its own server and UI. Each service keeps
its files under a private data directory for this checkout. `stack down` keeps the directory.
`stack down --purge` removes it. Review upstream data migration requirements before changing
versions. These [experimental presets](guarantees.md#scope) have no Stack snapshots.

| Preset | Minimum | Main listener | Additional ports | Readiness request | Data |
|---|---|---|---|---|---|
| `mailpit` | 1.27.6 | SMTP | `.http` for UI and API | `GET /readyz` on HTTP | `mailpit.db` |
| `meilisearch` | 1.0.0 | HTTP | None | `GET /health` | `data.ms/` |
| `qdrant` | 1.8.0 | HTTP | `.grpc` | `GET /readyz` | `storage/` and `snapshots/` |
| `temporal` | 1.8.0 | gRPC | `.http`, `.ui` and `.metrics` | `GET /api/v1/namespaces` on HTTP | `temporal.db` |

See [endpoints](commands.md#endpoints) for the variables applications receive. Stack runs
each of these servers away from the project's configuration files. It strips the server's
own `MP_*`, `MEILI_*`, `QDRANT_*` (also `RUN_MODE`) or `TEMPORAL_*` settings from its
environment, including during the version check. Application commands keep their settings.
Mailpit accepts any or no SMTP credentials over plaintext. Use test credentials only.
Stack disables Mailpit's release checks, Meilisearch analytics, Qdrant telemetry and
Temporal UI news fetching. Temporal also chooses ephemeral loopback ports for internal use.

Meilisearch requires glibc on Linux. Its 1.60.1 binaries require glibc 2.39 or newer on
both x64 and arm64. Check your host before pinning a release.

Stack's PostgreSQL and Valkey builds cover `macos-arm64`, `linux-x64` and `linux-arm64`; the
Linux ones need glibc 2.28 or newer, and there is no musl build. Postgres takes `latest`, a major
(`17`) or an exact release (`17.12`). The build lacks pgvector. If you need it, use a custom
service running PostgreSQL with the extension installed and enable it in each target database
with `CREATE EXTENSION vector`.

The `redis` preset runs [Valkey](https://valkey.io) 8.1, a Redis-compatible server under the
BSD-3-Clause licence: it speaks the Redis 7.2 protocol and commands, so `REDIS_URL`, `redis-cli`
and Redis clients work as before, but features only Redis 7.4 and later have (hash-field
expiry, vector sets) are absent. It accepts `version = "7"`, `"8"`, `"latest"` or no version,
all meaning the newest Valkey 8.1 release; any other version is `version_unavailable`. The first
`stack compile` of a project with a `redis` service says so once. Data an older Stack's Redis
wrote is never opened by Valkey: `up` refuses to start that service and leaves the data as it
was, with a hint to reset it (`stack down --purge`, then `stack up`) or to convert it by hand
with the Redis release that wrote it.

In a project's `[security]` table, `local_endpoints = "auth"` requires passwords for
PostgreSQL and Valkey on loopback. `"uds"` requires passwords on private Unix sockets
and disables TCP. Both modes reserve the presets' client settings and limit what a service
receives to verified direct dependencies. See [authenticated local endpoints](local-endpoints.md)
for supported pins and client examples. `clean_env = true` separately
[filters inherited variables](commands.md#clean-command-environments).

Use each preset at most once per stack. Every service of a preset exports the same variable
names (`DATABASE_URL` and `PG*` for every Postgres service, `REDIS_URL` for every Redis one),
so with two of them only one service's values could reach the app and the other could never
pass its instance check. A stack with two `postgres` or two `redis` services, from any mix of
bundles, the project and `[override.services]`, therefore fails `stack compile` (and `up`,
`exec` and `run`) with `invalid_service` naming each service and its layer, before any port is
reserved or service started. A service several layers define identically is one service and is
fine. For a second database of the same kind, use a service of your own with `run`; to replace
a bundle's preset service, set `[override.services.<name>]` to such a definition.

```toml
[services.web]
run = "exec python3 -m http.server $PORT --bind 127.0.0.1"   # `exec`: stopping it stops the server
ready_cmd = "curl -fsS http://127.0.0.1:$PORT/ >/dev/null"
port = "auto"                                                  # the default
watch = ["index.html"]
```

| Field | Default | Meaning |
|---|---|---|
| `preset` | none | Run that server with Stack's preset settings (`initdb -U postgres --auth=trust` for Postgres); `version` picks its release (default `latest`, pinned in stack.lock). `compile` refuses an unknown preset (`unlocked_service`) |
| `version` | `latest` | Preset services only |
| `run` | the preset's | Shell command (`/bin/sh -c`) the supervisor starts, in a process group of its own. It gets `$PORT`, the port stack assigned; the app gets it as `$<NAME>_PORT`, and a service without a preset also as `$<NAME>_URL` (`http://127.0.0.1:<port>`) |
| `ready_cmd` | none | Command the supervisor runs (`sh -c`, `sh` from the stack's PATH) until it succeeds before it reports the service running. Stack runs it the same way where it checks readiness itself; one it cannot run does not pass, and the error says why |
| `ready_port` | none (assigned port for TCP presets) | A TCP port to check before reporting the service running. Refused on a Unix-only preset |
| `port` | `"auto"` | `"auto"` takes a free port (20000-29999) from the [registry in Stack's state directory](guarantees.md), stable per checkout. A number pins it in the project's `stack.toml` or `[override.services]` only (`bundle_fixed_port` in a bundle) |
| `identity` | none | An [identity probe](identity-probes.md): without one a custom service is verified for liveness only |
| `watch` | `[]` | Files whose change after start `status`, `exec` and `run` report, with a `stack restart` hint |
| `setup` | none | Command run before each start of the service (migrations, seeding, `uv sync --frozen`): `sh -c` in the project, with the stack's tools and environment and `$PORT`, once the services it `depends_on` verified. Not run when `up` keeps a running service. A failure is `setup_failed` with its exit status and last lines, and the service is not started. A signal sent to Stack meanwhile is passed on to the setup and cancels the start (`cancelled`), however the setup exits |
| `depends_on` | `[]` | Services this one needs: they start, and pass their checks, before it does. `stack restart` of one (`--changed` too) restarts this one after it, and `up` restarting one (it died, say) stops this one first and starts it again after, so it reconnects. `stack restart` of this one alone needs the ones it depends on running and ready, or fails `dependency_not_ready` before stopping, setting up or starting anything. Names must be services of the stack, without cycles (`dependency_cycle`) |
| `init` | none | Tasks such as `["migrate", "seed"]` run in order once per new data directory. Ordinary `up` verifies every service first. A [prepared build](data.md#prepared-databases) starts applications only after copying the databases. A table with only `init` adds it to another layer's service. See [service data](data.md) |

Whatever the readiness settings, `up` verifies every service itself: the supervisor reports it
running, its process is alive, and the assigned port accepts connections, plus the preset's
instance check or the identity probe. `{{bundle_dir}}` expands in `run`, `ready_cmd`,
`identity.command` and `watch`. A service that exits on its own is not restarted: `status`
reports it not running and `stack up` starts it again. Postgres is stopped with `SIGINT` (its
fast shutdown), everything else with `SIGTERM`, each sent to the service's whole process group,
which is killed 10 seconds later if it is still there.

## Tools

A tool is a version request, or a table with `version` and the fields of a verified artifact:

```toml
[tools]
python = "3.13"                                # a catalog tool; stack.lock pins the exact release
jq = "1.7.1"                                   # same as jq = { version = "1.7.1" }
rg = { version = "14.1.1", github = "BurntSushi/ripgrep", asset = "ripgrep-{version}-{triple}.tar.gz", strip = 1, bin = ["."] }
git = "system"                                 # whatever the machine has, unverified
mytool = "path:tools/mytool"                   # a local directory, unverified
```

**Catalog tools.** Stack knows how to find, download and check these: `bun`, `fnox`, `go`, `jq`,
`node`, `pnpm`, `python`, `rust` and `uv` (and, for services, `cockroach`, `mailpit`,
`meilisearch`, `nats-server`, `postgres`, `qdrant`, `spicedb`, `temporal` and `valkey`).
A request is `latest`, a prefix such as `3.13` or `22`, or an exact release. Stack uses upstream
[checksums](commands.md#artifact-checksums) where available and hashes the download at lock
time for pnpm, Mailpit, Meilisearch and Qdrant.

Node also accepts npm ranges such as `node = ">=20 <23"`. Stack locks the newest matching
stable release. Pair this with an exact manager pin such as `pnpm = "9.15.9"` if your
`package.json` requests it, so pnpm has no reason to fetch a different version at startup.

A new Rust lock includes the compiler, Cargo, the standard library and, when available for
that target, rustfmt and Clippy. To add them to an older lock, run `stack compile --update`,
review the lock diff (other floating pins may move too), then run `stack install`.
Use `stack exec -- cargo fmt --check` and `stack exec -- cargo clippy` in the project.

**Verified artifacts.** Any other tool released as a download can be declared by where it
lives: `github = "owner/repo"` with an `asset` file name, or a `url` (HTTPS). `version` must be
an exact release, never `latest`. The `asset` and `url` may use `{version}`, `{os}` (`darwin`,
`linux`), `{arch}` (`amd64`, `arm64`) and `{triple}` (`aarch64-apple-darwin`,
`x86_64-unknown-linux-gnu`). A `github` release's tag is `v<version>` if it exists, else
`<version>`. The format comes from the file name: `.tar.gz` or `.tgz`, `.zip`, or anything else
taken as the executable itself. `strip` drops leading path components when unpacking, and `bin`
lists the directories of the unpacked tree that go on `PATH` (`.` is its top). `stack compile`
downloads each platform's file once and records its SHA-256 and size; a platform whose file does
not exist is recorded as having no build, with a warning.

**`system` and `path:`.** `system` uses whatever the machine has on `PATH`. `path:<dir>` puts
a directory of your own on `PATH` (its `bin` when it has one; relative to the checkout unless
absolute; until it is a directory, `compile` warns and commands fail with `missing_path`). Neither names a release, so nothing is
downloaded or verified and the result differs from machine to machine.

Anything else fails `stack compile`:

| Written | Error | Instead |
|---|---|---|
| A backend prefix (`npm:prettier`, `aqua:...`, `cargo:...`, `pipx:...`, `core:...`) | `tool_unsupported` | A catalog tool, a verified artifact, `system`, or `path:` |
| A tool outside the catalog with no `github` or `url` | `tool_unsupported` | The same |
| A `ref:`, `prefix:` or `sub-<n>:` version | `invalid_tool` | An exact release, a prefix such as `1.2`, or `latest` |
| Any other key in the table (an option an older Stack accepted, such as `pubkey` or `identity`), unless `[override.tools]` replaces the tool: the option is then ignored | `invalid_tool` | Remove it |

The hint lists the catalog and shows the shape of an artifact declaration. A template in a
version (`{{ ... }}`) is `invalid_tool` too.

`"1.93"` and `{ version = "1.93" }` are the same value. Layers that differ in any field
conflict, and only `[override.tools]` resolves it by replacing the whole value. `stack.lock`
records an artifact's declaration with its pin, so changing any field is a new request.

## Artifact lock settings

`[lock]` (`platforms`, `artifacts`) belongs to the project's `stack.toml` only; a bundle that
sets it is `bundle_invalid`. So does `[session]` (`default_ttl`, the lease a session gets when
the command starting it names none; see [leases](commands.md#leases)). Bundles cannot weaken or widen a project's artifact policy. See
[Artifact checksums](commands.md#artifact-checksums).

See [commands](commands.md) for compile options and [guarantees](guarantees.md) for locking and conflict rules.

[All docs](../README.md)
