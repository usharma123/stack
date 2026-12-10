# The no-mise tripwire

The tripwire is the runtime half of the #69 "mise is gone" proof. The whole-tree half is
[`verification/no-mise/`](../../../verification/no-mise/README.md). The tripwire runs Stack on a
machine where mise can't be used and fails if Stack used it anyway.

```sh
tests/e2e/no-mise-tripwire/harness.sh [--path-dir DIR]... <stack-binary> <command> [args...]
tests/e2e/no-mise-tripwire/self-test.sh     # needs no Stack binary
```

## What the harness sets up

The command runs with a clean environment. Only `LANG`, `LC_ALL` and `TERM` come from the
caller.

- **`PATH`** is built by the harness and not inherited from the caller. In order:
  1. the sentinel directory;
  2. the directory of the Stack binary;
  3. `/usr/bin:/bin:/usr/sbin:/sbin`;
  4. each `--path-dir`, in the order given.

  If a `mise` or `pitchfork` exists anywhere on that `PATH` outside the sentinel directory, the
  harness refuses to run (exit 2).
- **The sentinel directory** holds `mise` and `pitchfork`, plus `stack` (the binary under test)
  and `tripwire-fixture`. The `mise` and `pitchfork` sentinels are generated from
  [`sentinel.sh`](sentinel.sh), with an absolute bash in the first line and the log path written
  into the script. A command that clears its environment (`env -i PATH="$PATH" mise`, or
  `env -i /abs/path/mise`) still leaves evidence.

  Each time a sentinel runs, it logs its name, working directory, parent process and arguments,
  all shell-quoted. It says so on stderr and exits 87. If it can't write its log, it says that
  too.
- **Fresh directories.** `HOME`, `TMPDIR`, the XDG directories and
  `STACK_{STATE,DATA,CACHE}_DIR` are new, empty directories inside one work directory.
- **Locked mise directories.** `MISE_{DATA,CACHE,CONFIG,STATE}_DIR` point at directories with
  mode 000.
- **The project.** The working directory is `$TRIPWIRE_PROJECT`, an empty directory.
  `STACK_BIN` names the binary and `TRIPWIRE_WORK` the work directory.

## When it fails

A run fails with exit 3 if any of these happen:

- a sentinel ran;
- the sentinel log is missing or unwritable at the end;
- a mode-000 directory was changed, written into, replaced or removed;
- a file or directory named in [`provider-files.txt`](provider-files.txt) exists anywhere under
  the work directory afterwards, `TMPDIR` included.
  - Names are matched exactly. They cover:
    - mise and Pitchfork files: `mise.toml`, `.mise.*.toml`, `mise.lock`, `.mise-daemon-version`,
      `pitchfork.toml`, and any directory named `mise` or `pitchfork` such as `.config/mise`;
    - Stack's own provider caches: `mise-version.json`, `*.provider-env.json`, `mise.first`;
    - any `.stack/provider-config` directory, matched by path.

    `promises.js` does not match.
  - A scenario that plants such a file on purpose (a `.mise.toml` for `stack init --detect`)
    declares it with `tripwire-fixture <path>`. The file is then allowed as long as its content
    doesn't change.
- the final walk or the cleanup reports any error, for example an unreadable subtree.

If the command fails but nothing tripped, the harness exits 1.

## What it proves, and what it doesn't

The tripwire proves two things: no provider ran through `PATH` (or through the sentinel, however
it was invoked), and no provider file **persists** after the run.

It does not trace processes. A file written and removed during the command, or a mise binary
that Stack runs by an absolute path outside the sentinel directory, is not seen directly.
"Never written, even transiently" is proven by the whole-tree gate instead: it shows that no
code that writes such files remains.

## Cleanup safety

The harness records the device and inode of the work directory and of each mode-000 directory
when it creates them. Before every `chmod` or `rm`, it checks without following symlinks that
the path is still that same directory. If a path has been replaced, for instance by a symlink
to a directory elsewhere, the harness leaves it alone and fails the run.

- The mode-000 directories are restored to mode 700 and removed with `rmdir`. A directory the
  command wrote into is not empty, so it stays, readable.
- After a clean run the work directory is removed with `rm -r`, after `chmod -R u+w` (Stack's
  store keeps its entries read-only; `chmod -R` follows no symlink), but only once a check shows
  no mount point at or below it:
  - every directory below it is walked without following symlinks (`find -P`), and its device
    ID is compared with the work directory's. That is complete on macOS, which has no
    same-device bind mounts;
  - on Linux, `/proc/self/mountinfo` is also read, which lists same-device bind mounts too.

  If a mount point turns up, or any part of the check fails, the directory is kept and the run
  fails. The self-test hook `NO_MISE_TRIPWIRE_MOUNTS` can only add mount points; both checks
  always run. After a failed run the
  directory is kept as well, and its path is printed.
- Cleanup diagnostics are kept in variables, never in a file the command could have replaced.
  The final walk writes found paths NUL-terminated to a fresh `mktemp` file outside the work
  directory, so a found name containing a newline is reported as found, not as a `find` error.
- Signals that arrive while the mode-000 directories are being restored wait until that is
  done.
- If the harness gets TERM or INT, it sends TERM to the command, waits for it, cleans up and
  exits 143 or 130. It sends TERM even for INT, because a background command can't receive INT.
  A command that ignores TERM delays cleanup until it exits.

## Scenarios and platforms

[`scenarios.tsv`](scenarios.tsv) lists the scenarios, and [`scenarios.sh`](scenarios.sh) holds
them, one function each (`bash scenarios.sh <id>`, run from the harness). [`run.sh`](run.sh)
runs them through the harness against one binary:

```sh
tests/e2e/no-mise-tripwire/run.sh --check                    # the table alone: none pending
tests/e2e/no-mise-tripwire/run.sh --network <stack> [id...]  # every scenario (or those named)
tests/e2e/no-mise-tripwire/run.sh <stack>                    # only those that need no network
```

Every scenario starts from an empty store, so each one downloads the releases its `stack.lock`
pins (PostgreSQL and Valkey from `usharma123/stack-binaries`, the others from their upstream
releases) and is marked `network`. CI runs them in the `services` job, on Linux x64, Linux arm64
and macOS arm64, against the packaged binary. The `skills` scenario proves discovery and
`[skills]` links without running anything; no catalog release ships a skill tree yet, so it
checks that nothing is linked and `stack skill` answers `skill_not_found`, and it checks links
into the store once one does.

Run it as a non-root user, because root ignores mode 000. It needs bash and `stat` (BSD or GNU);
the scenarios also need git, jq, curl and perl in the system directories. It is meant for macOS
(bash 3.2, BSD userland) and Linux (GNU userland).
