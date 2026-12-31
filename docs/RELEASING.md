# CI and releases

## CI

`ci.yml` runs the same job on Ubuntu x64 and on an Apple Silicon Mac, on every pull request whatever branch it is
based on, on every push to `main`, and by hand (`gh workflow run ci.yml --ref <branch>`). `CI passed` is the one
check that `main` requires, and it is red unless both succeeded.

The commands are in `scripts/ci/check.sh`, so a check runs on your machine as it does in CI:

```sh
scripts/ci/setup.sh clippy rust
scripts/ci/check.sh clippy rust
```

| Step | Where | The fault it catches |
|---|---|---|
| `workflows` | Linux | A workflow that does not parse, runs untrusted input, asks for too many rights or uses an unpinned action; a mistake in a script |
| `dependencies` | Linux | A crate with a licence we cannot ship, from another registry, or without a version |
| `format` | Linux | Differences in layout that would hide the real ones in a review |
| `clippy` | both | A likely bug or a warning, in the code of either system |
| `rust` | both | Wrong behaviour. Linux tests the static musl build that is released |
| `python` | Linux | An adapter that breaks its contract, or that computes another digest than Rust for the same record. Runs on Python 3.10, the oldest supported |

- Every step runs even if an earlier one failed. Nothing is retried: a test that fails now and then has a cause.
- A pass is recorded under the hash of the checked-out files. When the same files come again, after a merge or a
  rebase that changed nothing, the job ends with a link to that run. A run by hand or a re-run always checks.
- `setup.sh` installs tools pinned by version and SHA-256. Rust is pinned in `rust-toolchain.toml`, Python packages in `adapters/uv.lock`.
- `audit.yml` compares the crates and Python packages with today's list of known vulnerabilities, each Monday and in a pull request
  that changes them. It is not required, because it can turn red without a change to the code.

## Release

1. Set the version in `Cargo.toml`, `Cargo.lock`, `npm/package.json`, and in the `git clone` of `README.md`, which is also the page on npm.
   Merge it, and wait for `CI passed` on `main`.
2. Make a draft of the release page with its text: `gh release create v1.2.3 --draft --title 'Stack v1.2.3' --notes-file <file>`. Only those who can
   write to the repository see it. Without a draft the page lists the merged pull requests.
3. Push the tag: `git tag -a v1.2.3 -m 'Release 1.2.3' && git push origin v1.2.3`.

`release.yml` then builds the four binaries, runs each one on its own system through the npm launcher (Intel Mac
under Rosetta), packs them with the licences of what is in them, installs the package and runs it, and publishes the package on npm and on GitHub. It
publishes only a commit of `main` whose own CI run on `main` succeeded; a pull request's run does not count. A version
with a hyphen goes to the npm tag `next`.

If publishing fails, re-run the failed job: it uses the same package, and skips what is already published. Never move
a release tag. To try a release without publishing, run `release.yml` by hand on a branch. A pull request that
changes the packaging does so by itself. Locally: `scripts/release.sh build aarch64-apple-darwin`.

npm trusts `release.yml` of this repository as publisher, so no npm token exists. The binaries need macOS 13 or later,
or Linux of any distribution, on x64 or arm64.
