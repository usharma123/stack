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

Needs bash 3.2 or later, git and a POSIX awk. It runs the same on macOS (BSD userland) and Linux
(GNU userland). A malformed data file or a bad argument exits 2 in every mode.

## What counts

The pattern, matched without regard to case, is

```
mise|pitchfork|provider_lock|stack_sidecars|lockfile_version|tracked-configs|trusted-configs|
provider-config|provider-env|mr_boxington|packslip|env_shell_expand|skip-deps|no-timings|
installs/<tool>|PREFER_MANAGED
```

The gate scans every path in `git ls-tree -r <commit>` and every text line in
`git grep -I <commit>`. Binary files get the path scan only. Each match is widened to its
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
| `line` | the matched line, with leading and trailing whitespace trimmed | every occurrence on any line of the path that equals the key. Use it for compatibility code and tests that stay after the cutover. It is keyed by the text, not the line number, so editing the line takes it out of the entry. |
| `blob` | the file's full git blob ID (`git rev-parse <commit>:<path>`) | every occurrence in the file, its path included, while the file has exactly that blob. Use it for retained historical evidence. Any edit to the file makes the entry **changed**, which is an error, and its occurrences become findings again. |
| `file` | `-` | every occurrence in the file, its path included. Only the gate's own files and the tripwire's (`verification/no-mise/`, `tests/e2e/no-mise-tripwire/`) may use this kind, because those files cannot pin their own blob IDs. |

An entry that disposes of nothing is **stale**. A stale entry is an error in `--enforce` and is
listed in `--report` and `--list`. When code moves or is deleted, its entries go with it.

The seed entries are the ones the #69 plan keeps past the cutover:

- the `.mise-daemon-version` marker reader;
- the `legacy_data_dir` lookup of data from mise presets, and their tests;
- `stack init --detect` reading `.mise.toml`, and its tests;
- the gate's own files and the tripwire's.

Migration diagnostics that name retired mise syntax, and any historical release notes that are
kept, are added as `line` and `blob` entries by the PRs that write or keep them.

## Baseline

Run `gate.sh` on a commit to get its burn-down count. Each PR in the series should lower the
numbers. On v0.1.28 (5d35a152) almost every occurrence is still live mise code, so the report
shows thousands of findings. That is expected.
