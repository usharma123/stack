# npm releases

Stack ships as `@ushawarma/stack`, with the `stack` command. The npm tarball
contains four native binaries: macOS x64/arm64 and Linux x64/arm64. Installation
needs Node.js 22.14 or later, and macOS 13 or later or any Linux distribution (the Linux
binaries are statically linked with musl). Windows is unsupported. Rust is not needed to install the package.
Nothing else is needed at run time: Stack downloads, verifies and installs tools and service
binaries into its own store, and runs services under its own supervisor. The PostgreSQL and
Valkey builds the presets use are released separately from `usharma123/stack-binaries`.

A single package keeps publication atomic. Its larger download includes all four
binaries, so installation works without postinstall scripts or GitHub downloads,
including `npm install --ignore-scripts`.

## Checks

`ci.yml` runs on pull requests, main pushes, and manual dispatch. `validate.yml`
builds the artifact that releases promote. A main push and a dispatch run all of it. A pull
request runs Checks, Build and Services on Linux x64 and macOS arm64 only. It leaves Linux
arm64, Intel Macs, the npm package and its installation to the main push that follows, or to
`gh workflow run ci.yml --ref <branch>`, which checks a branch on all four platforms before it is
merged. Use that for a change to the workflows, the packaging or code for one platform. No
release can come from a pull request's run. `validate.yml` does the following:

- Lints every workflow and the Dependabot configuration with pinned actionlint 1.7.12
  (shellcheck on every `run:` script) and zizmor 1.32.0, and the scripts CI runs with
  shellcheck 0.11.0 (`scripts/ci/lint.sh`); any finding fails.
- Checks the dependency policy in `deny.toml` with pinned cargo-deny 0.20.2 against the
  RustSec database at a pinned commit, offline (`scripts/ci/dependency-policy.sh pinned`),
  so a pull request's result depends on its own content. `audit.yml` checks the newest
  advisories and yanked crates weekly, on main and on demand.
- Runs the Node suite and locked Rust tests on each platform of the run. Checks use Nextest
  0.9.152 with the `ci` profile in `.config/nextest.toml`. All selected tests run even after
  a failure, with no automatic retries. Intel Macs finish installing Rust before running
  the timing-sensitive Node tests. The other three runners overlap those steps.
- Runs Clippy (`-D warnings`) for both Linux hosts, both musl release targets and both
  macOS targets. Apple Silicon checks both macOS targets, so a pull request still compiles the
  Intel code. A pull request does not lint the two Linux arm64 targets.
- Builds with Rust 1.93.1 and executes each native binary to verify its version. A pull request
  compiles the `stack` crate with 16 codegen units, not the 1 that `Cargo.toml` sets, so its
  Services test the same code in a slightly different build. A main push
  tests the binaries a release ships.
- Model-checks each TLA+ verify skill in its own job: every model on main pushes and manual
  dispatches, so on every commit that can be released. A pull request checks a model only when
  its skill, the scripts in `verification/`, `validate.yml` or a `.gitattributes` differ from the
  base commit. The lint job finds which (`verification/changed.sh`), and no other model starts a
  job. Each job checks the TLC 1.7.4 jar's
  SHA-256 and runs the baseline, historical mutants, witnesses and limits within a budget
  of four workers. The exhaustive ports and MCP search uses two of those workers.
  The Rust tests each skill links run in Checks with all others. On Linux, Checks requires
  `psql` and fails unless its Nextest report shows every linked test passed.
- Tests OCI publication, digest replay, moved-tag updates, and rejected uploads
  against a real Docker registry in Checks on Linux x64, with the binary its tests built.
- Runs the packaged binary of Linux x64, Linux arm64 and macOS arm64 (checked against its
  build-info first) on a clean machine (`tests/e2e/clean-machine.sh`: a new HOME and an empty
  store, then doctor, compile --locked, up, exec and run against Postgres, and down), through every native service scenario, the multi-worktree isolation test and
  the Postgres template clone with the path it must take (copy on ext4, clonefile on APFS,
  reflink on a loop-mounted XFS image). Linux also runs the bind mount and PID namespace
  regressions in namespaces of their own. macOS x64 is built, tested and install-smoked only.
- Runs the library tests that use a real server in Services, with Stack's PostgreSQL 17 and
  Valkey 8: those named `real_server_*`, a name the fixture that finds the server insists on
  wherever the test runs. A missing server, an ignored test or an empty run fails the job. Checks runs every
  other library test. Both Linux architectures also run the `pgtemplate` ones with PostgreSQL 18.
  Each run requires a complete install and checks the major reported by a restarted
  server that retained the writes to its clone.
- Checks each artifact's commit, version, platform, and SHA-256 before packing.
- Installs the packed tarball on all four runners with scripts disabled and tests
  version/help, argument errors, compilation in a path with spaces, and locked replay.

Actions are pinned to commit SHAs. CI checks the SHA-256 of the downloaded linters, cargo-deny
and TLC jar. Dependabot proposes action and Cargo updates a week after their
release. Builds use Cargo.lock and no
release build on a main push or a manual dispatch restores cached dependencies. After
uploading its verified binary, a main build can seed that platform's dependency cache
for pull requests. Separately, Checks writes the debug dependency cache for each OS and
CPU. Services can read it and build normally on a miss.
CI verifies the SHA-256 of each Nextest archive before extracting it.

The PostgreSQL 18.7 fixture comes from [theseus-rs/postgresql-binaries 18.7.0](https://github.com/theseus-rs/postgresql-binaries/releases/tag/18.7.0).
It stays under the runner's temporary directory, outside Stack's store and off `PATH`.
To refresh it, verify the x86_64 and aarch64 Linux GNU archives against the publisher's
`.sha256` files and release asset digests. Update the URL and both hashes in
`validate.yml`, then run both Linux jobs.
To require the tests locally, set `STACK_REQUIRE_PGTEMPLATE=1` and `STACK_TEST_PG_BIN`
to a PostgreSQL 17 or 18 `bin` directory and run
`cargo +1.93.1 test --locked --lib pgtemplate::tests::real_server_ -- --nocapture`.

Packaging starts when all four native builds pass. Each Services job waits only for its
own binary. Its two scenario workers share one port registry. Once the second worker
exits, the first runs the three scenarios that check machine-wide reclamation in sequence.
All four platforms install the uploaded tarball. The two macOS installs run
in sequence to keep each workflow run at or below four simultaneous macOS jobs.

Every runner job and step has a timeout. Script subprocesses have hard kill deadlines of
30 seconds for local checks, 60 seconds for each GitHub API command, and three minutes
for npm install or publish. Workflows default to no token permissions. Jobs grant only
the reads they need, with OIDC limited to publication. `tests/ci.test.mjs` checks these
policies. No `run:` script interpolates an expression. Checkouts never persist credentials.
A newer run of a pull request replaces its older one, and a newer dispatch on a branch replaces
an older dispatch on that branch (branch names compared ignoring case), never a pull request's
run. Each main push, dispatch on `main` (or a case variant of it) and tag dispatch runs in a
concurrency group of its own, so no other CI run cancels or replaces it; releases cannot cancel
an active publication. Release runs queue instead of replacing pending
releases. Set the `CI passed` job as a required branch protection check. It requires every job
in `validate.yml` to succeed, through that workflow's verdict job, except that a pull request must
have skipped exactly the jobs the verdict names, and the models if none changed. Any other skipped job counts as a failure,
though GitHub would count it towards a successful workflow. A cancelled
(superseded) run records `CI passed` as cancelled, never as a pass.
The Docker-based `tests/e2e/run.sh` remains an additional manual check.

## npm account setup

The first package publication needs an authenticated npm maintainer. Once npm
recognizes the package, configure its trusted publisher in package settings:

- Owner: `usharma123`
- Repository: `stack`
- Workflow filename: `release.yml`
- Environment: leave blank
- Allow direct `npm publish`

See [npm trusted publishing](https://docs.npmjs.com/trusted-publishers/).
The workflow uses Node 24.16.0, whose npm supports OIDC, and grants `id-token: write`
only to the publish job. It does not store an npm token. Public releases require
provenance. Protect `main` and `v*` tags so only maintainers can initiate releases.

To bootstrap a new package, use a reviewed `npm-package` artifact from a successful
CI run. Extract the `.tgz` and publish it with an authenticated maintainer session:

```sh
npm login
npm publish ./ushawarma-stack-0.1.0.tgz --access public --ignore-scripts
```

That manual bootstrap does not carry CI provenance. Configure trusted publishing,
then bump the version before the first automated release. Do not rerun a tagged
release against that manually published version; the workflow rejects its missing
provenance.

## Release

1. Update the same version in `Cargo.toml`, the `stack` entry in `Cargo.lock`, and
   `npm/package.json`. Use a SemVer version, such as `0.1.1` or `0.2.0-beta.1`.
   Optionally add curated release notes at `docs/releases/vX.Y.Z.md`; if omitted,
   GitHub generates categorized notes from merged PRs via `.github/release.yml`.
2. Merge the change into main and confirm `CI passed`.
3. Create and push an annotated tag matching the version:

   ```sh
   git tag -a v0.1.2 -m 'Release 0.1.2'
   git push origin v0.1.2
   ```

`release.yml` runs only when a `v*` tag is pushed. It selects the latest eligible
`ci.yml` run for that exact commit and requires the run to have completed
successfully. It downloads that run's immutable `npm-package` artifact by ID,
checks the artifact digest, then verifies the tarball's package name, version,
source commit and all four binary checksums. It does not rebuild or repack.
Eligible sources are main push runs and recovery runs manually dispatched on the
exact release tag. PR runs and dispatches on other refs are excluded.

After `publish` verifies the npm package, the separate `github-release` job
(the only job granted `contents: write`, isolated from `publish`'s OIDC identity)
re-verifies the exact same tarball, prepares `stack-X.Y.Z.tgz`, `SHA256SUMS`,
and release notes via `scripts/release-notes.mjs` (using `docs/releases/vX.Y.Z.md`
when present, else GitHub's generated release notes), and creates or updates the
GitHub Release idempotently.

It accepts only commits on `origin/main` in `usharma123/stack`, with a tag matching
the Rust/npm version. Only the publish job receives `id-token: write`; selection
and downloading use `actions: read`. The selection job records the source run,
commit, artifact ID and digest in its job summary.
Stable versions use `latest`; prereleases use `next`.
The publish script checks the immutable version first. An existing version is
accepted only if its SHA-512 integrity matches the exact packed tarball and it has
provenance. After publication it retries registry reads and tarball downloads for
propagation for up to 15 minutes, including request time. Retries back off from 10
to 60 seconds and log the elapsed time and last failure. Each request, including
its response body, has a 15-second timeout capped by the remaining budget.
Integrity or provenance mismatches and HTTP authentication failures stop immediately.
The publish step has a 22-minute timeout to also cover the bounded preflight and
three-minute npm publish command; the job has 30 minutes for setup and installation.
Verification waits for the package index used by npm install and checks the
downloaded tarball. A separate step performs a clean registry installation.

If publication failed or its response was lost, rerun the failed publish job to
reuse the original artifact. Never move a release tag or republish different bytes
under an existing version. Artifacts expire after 30 days. If selection fails because main CI is unfinished
or failed, fix or finish that run before rerunning the release. If its artifact
expired before publication, regenerate it with `gh workflow run ci.yml --ref vX.Y.Z`,
using the exact release tag. Wait for that complete CI run to pass, then rerun the
failed release selection job. This works even after GitHub's 30-day workflow-rerun
window has closed. The release still verifies that the tag's commit belongs to main
and that the package identity matches; this command does not publish anything.

A rebuild may produce different bytes. For an already published version, retain
and reuse the selected artifact; if it is unavailable, release a new version.
Fix authentication errors rather than repeatedly publishing. A newer failed or
unfinished eligible run for the commit blocks promotion even if an older run passed.

GitHub release concurrency uses `queue: max` to retain pending releases, and `ci.yml`
calls `validate.yml` with the self-repository form `uses: $/...`. actionlint 1.7.12 knows
neither yet; `.github/actionlint.yaml` ignores exactly those two diagnostics in those two
files. Run the same lint CI runs with `scripts/ci/lint.sh`.

## Local packaging check

Build `cargo build --locked --release`, then run
`node scripts/artifact.mjs darwin-arm64` on an Apple Silicon Mac, or the matching
platform on another supported machine. Collect the other native artifacts from
CI, place them under `artifacts/<platform>/`, then run:

```sh
node scripts/package.mjs
mkdir -p dist
npm pack ./npm --pack-destination dist
node scripts/smoke-install.mjs dist/*.tgz
```

Never label a cross-platform binary as a different platform to make assembly pass.
