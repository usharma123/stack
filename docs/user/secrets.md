# Secret grants

A task or command can be granted named secrets. Stack resolves only the granted names, after
services verify, and keeps the values out of everything it writes. With `--json` and over MCP,
granted values are replaced in the captured output.

Values come from two places, key by key:

1. **The built-in store** (`stack secrets`): one file per project under Stack's state
   directory, outside every worktree, shared by all worktrees of the repository. Import your
   `.env` once and every new worktree has it, without a plaintext copy inside the workspace.
2. **[fnox](https://github.com/jdx/fnox)**, optional: when the stack pins `fnox` in `[tools]`,
   keys the store does not hold are resolved through that release.

A grant decides what stack injects and what it redacts. It is not access control: any command
stack runs can read the store file or call fnox itself and read every secret your user can,
granted or not, and a value read that way is not redacted. See [Boundary](#boundary).

```toml
# stack.toml
[tasks.deploy]
run = "./deploy.sh"
services = ["postgres"]
secrets = ["DEPLOY_KEY", "SENTRY_DSN"]
```

```sh
stack secrets import .env                          # once, from any worktree; then delete .env
printf %s "$TOKEN" | stack secrets set DEPLOY_KEY  # or one value, from stdin only
stack run deploy                                   # granted DEPLOY_KEY and SENTRY_DSN
stack exec --secret DEPLOY_KEY -- ./release.sh     # one command, repeat --secret for more
stack --json exec --secret DEPLOY_KEY -- ./check.sh
```

`stack run` and `stack_run` grant exactly the task's list and accept no additions. `secrets`
lists names, never values, so bundles may declare it; two layers defining one task must agree
on the whole task, as for any other field.

## The built-in store

| Command | Does |
|---|---|
| `stack secrets import <PATH>` | Parse a dotenv file (`-` reads stdin) and add or update every key in it, or change nothing if any line is invalid. Prints the key names and how many were added, updated and unchanged |
| `stack secrets set <NAME>` | Store one value read from stdin only. On a terminal it prompts with echo off (refused with `--json`, see below); otherwise it reads all of stdin and strips one trailing `\n` or `\r\n`. There is no value argument, so a value never reaches argv or shell history |
| `stack secrets list` | The stored names, sorted. Never values, lengths or hashes |
| `stack secrets rm <NAME>` | Remove one key (`secret_missing` if it is not stored) |

There is no `get`, `show` or `export`: no Stack command prints a stored value. The commands
honour `-C <dir>` and `--json`, and need neither `stack compile` nor mise. There is no MCP
tool for them. When the arguments to `stack secrets` cannot be parsed (for example a stray
`--value=...`), the `usage` error is a fixed message that repeats none of them, and `set` and
`rm` name a key in a message only once it is a valid name.

**The prompt.** Echo is turned off before the prompt is printed. Stack reads the terminal itself
in non-canonical mode, handling erase, kill and end-of-file, so the terminal's line limit
cannot cut a paste short or stall it. A value longer than 64 KiB is read to the end of its line
and refused whole (`secret_import_invalid`, nothing stored); pipe longer or multi-line values on
stdin instead. The terminal's settings are restored on success, on error, at end of input, and
on `SIGINT`, `SIGTERM`, `SIGHUP` and `SIGQUIT` (restored in the signal handler, after which the
signal ends the command as it normally would). With `--json` and a terminal on stdin, `set`
never prompts: it is a `usage` error.

**Which store.** Inside Git, a project's store is keyed by the repository's common directory
and the project's subdirectory within the worktree: every linked worktree of the repository
shares it, while a separate clone, or another subproject of a monorepo, has its own. Outside
Git it is keyed by the checkout's path. Moving or re-cloning the main repository directory
starts a new, empty store; the old one is orphaned (import again, and remove the old file).

**Where it lives.** `$STACK_STATE_DIR/secrets/<key>.json`, by default
`$XDG_STATE_HOME/stack/secrets/` or `~/.local/state/stack/secrets/`. The directory has mode
`0700`, the file and its `<key>.lock` mode `0600`, all created with that mode. The state
directory is opened without following a link and confirmed, by device and inode, to be the
directory whose placement was checked.

**How a write lands.** Every `set`, `import` and `rm` that changes something takes the lock
alone, then confirms the lock is still the file at its name (a lock removed or replaced
meanwhile is opened again, a bounded number of times). The new contents go first to a private
staging file, `<key>.staging`, created exclusively with mode `0600` in the same directory; it is
written and synced, the lock is checked again, and only then is it renamed over `<key>.json`.
Only the final store file is ever read for values. The staging file is removed when a write
fails; a crash or power loss mid-write can leave it (mode `0600`, beside the store) until the
next write removes it. If the rename succeeded but syncing the directory failed, the command
reports an `io` error saying the store was written but the change may not survive a crash;
running it again is safe. A change that would make the file larger than the 1 MiB stack reads
back, counting JSON escaping and the final newline, or hold more than 1,000 keys, is refused
(`secret_import_invalid`) before the staging file is created. Concurrent `set` and `import`
calls are serialized by the lock and all land.

**What is refused** (`secret_store_invalid`, before any value is read or written, and the file
is never rewritten):

- **Placement.** A store directory any of whose ancestors contains a `.git` entry (file or
  directory) or is itself a Git directory, or that lies inside the project, its worktree, the
  repository's Git directories, or any linked worktree listed in `<common dir>/worktrees/*/gitdir`.
  Stack checks this from the files on disk and never runs `git`, so `GIT_DIR`, `GIT_WORK_TREE`
  and a missing `git` change nothing; if that list of worktrees cannot be read, the store is
  refused. Readers apply the same rule whenever the store directory exists. Set
  `STACK_STATE_DIR` elsewhere, for example when `$HOME` itself is a Git repository.
- **The files.** A store directory, file or lock that is a symbolic link, not a regular file or
  directory, or not owned by you; a directory whose mode is not exactly `0700`, or a file or
  lock whose mode is not exactly `0600` (no setuid, setgid or sticky bit either); a file or lock
  with more than one hard link; on macOS, any access control list entry on the directory, file
  or lock (`chmod +a`), or an ACL that cannot be queried. On Linux a POSIX ACL entry shows in
  the group permission bits, so the exact-mode rule refuses it.
- **Reading it.** Permission denied on any of them; a file over 1 MiB, not valid JSON, of an
  unknown `schema_version`, recorded for another project, or holding an invalid name or value.

Other I/O failures are `io`. Errors never quote the file.

### Dotenv format

Input is at most 1 MiB of UTF-8 (a leading BOM is ignored) with no NUL byte, and the store holds
at most 1,000 keys of at most 64 KiB each.

- Lines end in `\n` or `\r\n`; a carriage return anywhere else, including a bare `\r` at the
  very end of the input, is refused. Blank lines and lines starting with `#` are skipped.
- `KEY=value`, optionally preceded by `export` and whitespace (`EXPORT_FOO=x` is the key
  `EXPORT_FOO`). Whitespace around `=` is ignored.
- Keys follow the [rules for names](#rules-for-names) and may not be `PATH` or start with
  `STACK_`, `MISE_`, `__MISE` or `PG`.
- Unquoted values are trimmed and end at a ` #` comment. They are literal: no escapes, no `$`
  expansion.
- `'single'` quotes are literal and may span lines.
- `"double"` quotes may span lines and understand `\n`, `\r`, `\t`, `\\` and `\"`; any other
  backslash escape is refused. No `$` expansion.
- After a closing quote only whitespace or a comment may follow.

A key listed twice, an empty value, an unclosed quote or any other violation refuses the whole
file (`secret_import_invalid`) with its 1-based line number and a fixed reason, never the line
itself. `set` applies the same name, size, encoding and non-empty rules.

## fnox

When the stack lists `fnox` in `[tools]`, it must be pinned to a release, and keys the store does
not hold are resolved through it. The values come from fnox's own `fnox.toml`, beside
`stack.toml` (or fnox's global configuration):

```toml
# stack.toml
[tools]
fnox = "1.39.0"
```

```toml
# fnox.toml: fake values for trying grants out; never put a real secret in a plain provider
[providers.plain]
type = "plain"

[secrets]
DEPLOY_KEY = { provider = "plain", value = "fake-deploy-key-0001" }
SENTRY_DSN = { provider = "plain", value = "https://fake@example.invalid/1" }
```

**Precedence.** For each granted key the built-in store answers first. Only the keys it lacks
are asked of fnox, and a grant the store fully satisfies never runs fnox. Without a fnox pin, a
key the store lacks is `secret_missing`, with a hint naming `stack secrets set` and `stack
secrets import`.

**Over MCP.** Which calls get values injected by Stack:

- `stack_run` of a task that declares `secrets`: the declared keys, from the store and then fnox,
  like the CLI.
- `stack_exec` with `secrets`: only keys fnox supplies. A key the built-in store holds is
  refused (`secret_unsupported`) and nothing runs.
- No other call (`stack_exec` without `secrets`, service and status tools) receives a value
  from Stack.

This decides only what Stack injects. The command an agent runs, through either call, runs as
your user and can read whatever your user can, the store file included. Declare a task and call
`stack_run` to grant a stored key.

## Rules for names

Checked when the stack compiles and, for `--secret`, before any provider call. Every problem is
`invalid_secret`.

- A name matches `[A-Z_][A-Z0-9_]*` and is listed once.
- A stack that lists `fnox` in its `[tools]` must pin it to a release. Stack adds nothing
  implicitly.
- A grant may not name a variable stack controls: `PATH`; anything starting `STACK_`, `MISE_`,
  `__MISE` or `PG`; a key of `[env]`; `UV_PYTHON` and `UV_PYTHON_PREFERENCE` when Python is
  pinned; and every endpoint variable of every service
  (`DATABASE_URL`, `REDIS_URL`, and `<NAME>_HOST`, `<NAME>_PORT`, `<NAME>_URL`).

## How values are resolved

Only for a command with at least one grant, after services verify, the built-in store is read
(under a shared lock; nothing is created when there is no store) and supplies every key it
holds. The steps below run only for the remaining keys, and only when the stack pins fnox:

1. The `fnox` on the command's `PATH` must be the release `stack.lock` pins. Otherwise the
   command does not run (`secret_unavailable`). A pinned fnox that is not installed stops
   `exec` earlier, with `tools_not_installed`; run `stack install`. `stack run` installs it
   first, like any other missing pin of the task, so a fresh checkout's first secret task works.
2. Stack runs `fnox env --json --describe`, which reads no values, then `fnox env --json --keys
   <names>`, both non-interactive and bounded by 30 seconds. File secrets, leases and keys that
   cannot be injected into an environment are refused before any value is requested.
3. Only the requested keys are set. If fnox asks to set a protected variable, nothing is
   applied (`invalid_secret`). If it asks to remove one, or a granted key, the variable is kept
   and, for a protected one, the result says so in `warnings`.

Values from the store and from fnox pass the same checks: a key that stack controls in the
command's environment is `invalid_secret`, and the [redaction](#redaction-in-captured-output)
rules apply to all of them alike.

Nothing fnox prints reaches you through stack, because its output can quote configuration lines
and therefore values. Errors carry stack's own message, key names, fnox's error kind, the exit
status and whether the deadline passed. Run `fnox env --json --describe` yourself to see
fnox's own diagnostic.

| Code | When |
|---|---|
| `invalid_secret` | malformed, duplicate or protected name; fnox listed without a release; a source supplied a protected key |
| `secret_import_invalid` | a dotenv file or `set` value is malformed, not UTF-8, holds a NUL byte, or exceeds a size or count limit |
| `secret_missing` | neither the store nor fnox holds a key, or fnox could not resolve it |
| `secret_store_invalid` | the store is a link, of the wrong type, owner or exact mode, has an extra hard link or an ACL entry, sits inside a worktree, a Git directory or under a `.git` entry, keeps having its lock replaced, or cannot be read (permission denied, too large, invalid) |
| `secret_unavailable` | fnox is not locked, not installed or not the pinned release, failed, timed out, or answered outside its protocol |
| `secret_unsupported` | file secret, lease, key not injectable into an environment, a captured value stack cannot redact safely (see below), or a store-held key granted to an ad-hoc MCP `stack_exec` |

## Redaction in captured output

With `exec --json`, `run --json`, MCP `stack_exec` and `stack_run`, every granted value is
replaced by `[redacted:KEY]` in stdout and stderr as the output streams in, before it is bounded
to 64 KiB. A value split across reads, repeated, or overlapping another value is still replaced,
and timeout results are redacted the same way.

In captured mode, values shorter than 8 bytes are refused: replacing every occurrence of a short
string would mangle output. This is a usability limit, not a security property. Values that
could be confused with stack's own markers, such as `redacted` itself, are refused too.

Results list granted names under `secrets`. Key names are not secret; choose values that are not
also key names.

## Boundary

- **The store keeps values out of the workspace, nothing more.** They are plaintext at rest,
  protected only by file mode `0600` in a `0700` directory. It removes accidental exposure (a
  `.env` an agent reads, searches or commits in every worktree); it does not stop a process
  running as your user, which can read the file directly. A granted command that prints its
  environment in an encoded form (base64, hex, split across lines) is not redacted either.
- **Grants are not access control.** Stack does not sandbox the command. It, or anything it
  starts, can run `fnox get`, `fnox exec` or the provider's own CLI and read any secret the
  user and provider allow, including ones never granted. Only granted values are redacted:
  an ungranted value the command reads itself appears in captured output as it was printed.
- **Terminal output is not redacted.** Without `--json` the command owns the terminal and a
  command that prints a value prints it.
- **Transformed values are not caught.** A value the program encodes, hashes or splits no longer
  matches literally.
- **Inherited variables pass through.** Variables your shell already had reach the command as
  before. A grant adds the granted keys; it is not a sandbox, and children inherit what the
  command received.
- **fnox chooses its own configuration.** fnox reads `fnox.toml` from the project upward, its
  global configuration, and `FNOX_PROFILE` and other `FNOX_*` settings. Stack only binds which
  fnox release runs.
- **Non-interactive is best effort.** fnox's prompts and browser logins are disabled, but a
  provider can still show an operating-system dialog. The deadline bounds the wait.
- **fnox's own state is fnox's.** Stack writes no value to `stack.lock`, generated
  configuration, `.stack/`, session records or logs; stored values are only in the store file.
  fnox and its providers may keep their own caches.

For file secrets, leases, interactive logins or a whole profile, `stack exec -- fnox exec --
<command>` still works, with fnox's own rules and no redaction by stack.

## doctor

When tasks declare secrets, `stack doctor` names each declared key that the built-in store does
not hold and fnox (when listed) does not know (a `secrets` check, or `fnox` when the stack lists
fnox). When the stack lists `fnox` it also reports whether the pinned release is locked and
installed and checks, without resolving any value, that the remaining names are known and
injectable. It never prints a value.

[All docs](../README.md)
