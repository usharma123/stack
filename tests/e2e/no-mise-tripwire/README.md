# The no-mise tripwire

The tripwire is the runtime half of the #69 "mise is gone" proof. The whole-tree half is
[`verification/no-mise/`](../../../verification/no-mise/README.md). The tripwire runs Stack on a
machine where mise can't be used and fails if Stack tries to use it anyway.

```sh
tests/e2e/no-mise-tripwire/harness.sh <stack-binary> <command> [args...]
tests/e2e/no-mise-tripwire/self-test.sh     # needs no Stack binary
```

- [`sentinel.sh`](sentinel.sh) is installed as both `mise` and `pitchfork`. It goes first on
  `PATH`. Each time it runs, it appends one line to `$TRIPWIRE_LOG` with its name, the working
  directory, the parent process ID and command, and the arguments (all shell-quoted). Then it
  exits 87.
- [`harness.sh`](harness.sh) runs the command with a clean environment:
  - fresh `HOME`, XDG and `STACK_{STATE,DATA,CACHE}_DIR` directories;
  - the sentinels on `PATH`, with `stack` (the binary under test) and `tripwire-fixture` beside
    them;
  - `MISE_{DATA,CACHE,CONFIG,STATE}_DIR` pointing at mode-000 directories;
  - the empty directory `$TRIPWIRE_PROJECT` as the working directory.

  The run fails (exit 3) if a sentinel was run, if a mode-000 directory was changed, or if any
  file or directory whose name contains `mise` or `pitchfork` exists under the work directory
  afterwards (`mise.toml`, `.mise.toml`, `mise.lock`, `.config/mise/**`, `pitchfork.toml`,
  state directories and so on). A scenario that plants such a file on purpose, such as a
  `.mise.toml` for `stack init --detect`, declares it with `tripwire-fixture <path>`. The file is
  then allowed as long as its content doesn't change. If the command fails but nothing tripped,
  the harness exits 1.

  The mode-000 directories are always restored and removed. After a clean run the work directory
  is removed too. After a failed run it is kept, and its path is printed.
- [`scenarios.tsv`](scenarios.tsv) lists what the cutover PR must run through the harness. Every
  entry is `pending` for now: today's Stack needs mise, so none of them can pass yet.

Run it as a non-root user, because root ignores mode 000. It runs on macOS (bash 3.2, BSD
userland) and Linux (GNU userland).

The tripwire covers what Stack runs through `PATH` and what it writes into the directories it is
given. A mise binary that Stack finds by an absolute path outside those directories would not be
caught by the sentinel. Any files that binary wrote under the work directory would still fail
the run.
