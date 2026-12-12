# The no-mise gate

Stack is removing mise and Pitchfork (issue #69). The last PR of that series has to show they are
gone. This gate is that check. It looks at one commit's paths and text and accounts for every
occurrence of a mise, Pitchfork or provider name. For now it only reports; the cutover PR
switches CI to `--enforce`.

```sh
verification/no-mise/gate.sh              # report on HEAD: counts by top-level area, exit 0
verification/no-mise/gate.sh --enforce    # exit 1 on any finding or stale/changed allow-list entry
verification/no-mise/gate.sh --list       # every finding as TSV: area kind path line token text
verification/no-mise/gate.sh <commit>     # any commit; the data files are read from this directory
verification/no-mise/self-test.sh         # the gate's own tests, in throwaway repositories
```

Needs bash 3.2 or later, git and a POSIX awk. It is
meant to run the same on macOS (BSD userland) and Linux (GNU userland).

Exit status 2, in every mode, means one of these:

- a malformed data file;
- a bad argument;
- a commit the gate refuses to represent: a tracked path or symlink target containing a
  newline, a tab or another control character, or a submodule, whose contents can't be scanned.

## What counts

The pattern, matched without regard to case, is

```
mise|pitchfork|provider[-_]lock|stack[-_]sidecars|lockfile[-_]version|tracked[-_]configs|
trusted[-_]configs|provider[-_]config|provider[-_]env|mr[-_]boxington|packslip|
env[-_]shell[-_]expand|skip[-_]deps|no[-_]timings|installs/<tool>|PREFER[-_]MANAGED
```

`-` and `_` are interchangeable inside every multi-word name, so `provider-lock` counts as
well as `provider_lock`.

Two of the names are flags that are also English phrases: `no-timings` and `skip-deps`. They
count only as whole words, meaning no letter, digit or underscore immediately before or after.
So `--no-timings` and `no_timings` count, but `assert_no_timings` does not. Every other name
counts inside a longer identifier too, as in `is_mr_boxington`, `has_provider_config` and
`FAKE_MISE`.

The gate scans:

- every path in `git ls-tree -r -t <commit>`, directories included, so an empty directory
  named `mise` counts;
- every line of every tracked blob, via `git grep -a <commit>`. `.gitattributes` can't hide a
  file: `binary` and `-diff` are ignored. A binary blob that contains a name is a finding like
  any other. Its line is printed with control characters shown as `?`, and it is allow-listed
  with a `blob` entry. A line that holds a NUL never matches a `line` entry, only a `blob`
  entry;
- the target of every symlink, as line 1 of the link's path. `git grep` skips symlinks. Each match is widened to its
**token**: the letters and digits on either side of it. A token ends at any other character
(`_`, `.`, `-`, `/` and so on) and at a lower-to-upper-case step. So `FAKE_MISE`,
`mise.toml` and `FakeMise` all give the token `mise`, while `Promise` and `PromiseLike` give
`promise`. Each token occurrence is then handled separately:

1. **An ordinary word.** If the token is listed in [`words.txt`](words.txt), it is filtered out.
   Other occurrences on the same line still count, so in `the promise of mise` the `mise` is
   still a finding. Every word in the list must match the pattern.
2. **Allow-listed.** If an entry in [`allow.tsv`](allow.tsv) covers the occurrence, it is
   disposed of.
3. **A finding.** Anything else is reported.

## The allow-list

`allow.tsv` has four tab-separated fields per entry: kind, path, key and reason. The reason is
required.

| kind | key | covers |
|------|-----|--------|
| `line` | the matched line, with leading and trailing whitespace trimmed | every occurrence on the one line of the path that equals the key. Use it for compatibility code and tests that stay after the cutover. It is keyed by the text, not the line number, so editing the line takes it out of the entry. If a second line equals the key, the entry is **ambiguous**, which is an error. |
| `blob` | the file's full git blob ID (`git rev-parse <commit>:<path>`) | every occurrence in the file, its path included, while the file has exactly that blob. Use it for retained historical evidence. Any edit to the file makes the entry **changed**, which is an error, and its occurrences become findings again. |
| `file` | `-` | every occurrence in the file, its path included. Only the gate's own files and the tripwire's (`verification/no-mise/`, `tests/e2e/no-mise-tripwire/`) may use this kind, because those files cannot pin their own blob IDs. |

An entry that disposes of nothing is **stale**. Stale, changed and ambiguous entries are errors
in `--enforce`, and `--report` and `--list` list them. When code moves or is deleted, its entries go with it.

The seed entries are the ones the #69 plan keeps past the cutover:

- the `.mise-daemon-version` name constant that the marker reader uses;
- the `legacy_data_dir` lookup of data from mise presets, and the test fixture that plants
  such data;
- `stack init --detect` reading `.mise.toml`, and its tests;
- the gate's own files and the tripwire's.

The plan keeps read-only compatibility only. Code and tests that write a mise name fresh stay
findings until the cutover removes them. One example is a freshly initialised database getting
a `.mise-daemon-version` marker. Lines that write through the constant without naming it
(`VERSION_FILE`) contain no match, so the gate cannot see them.

Migration diagnostics that name retired mise syntax, and any historical release notes that are
kept, are added as `line` and `blob` entries by the PRs that write or keep them.

## Baseline

Run `gate.sh` on a commit to get its burn-down count. Each PR in the series should lower the
numbers. On v0.1.28 (5d35a152) almost every occurrence is still live mise code, so the report
shows thousands of findings. That is expected.
