# Agents working in this repository

This file holds rules for coding agents and the people directing them.

## Commits

- **No agent credits.** Commit messages carry no agent attribution: no `Co-Authored-By`
  trailer for a model and no "generated with" line. Read the commit message before pushing.

## Review

These rules apply to every reviewer and every author, human or model.

- **A verdict is input, not a gate.** A reviewer's "request changes" does not block a change
  and a reviewer's "approve" does not clear one. Evidence does: CI, tests, a reproduction, the
  code itself.
- **A finding needs something to check.** A reviewer raising a defect names the affected
  behaviour and the relevant code, and gives a failing test, a reproduction or a concrete
  counterexample. A finding without one may be answered with a request for it.
- **Fix what is demonstrated.** Correctness, security and compatibility failures, and failures
  against the agreed scope, are fixed before merge once demonstrated.
- **Defer the rest in the open.** Optional hardening, speculative risks and out-of-scope
  requests become follow-ups, recorded where the next person will find them, with a one-line
  reason.
- **Objections may be closed with a reason.** The owner of the decision may decline a finding
  with a brief, evidence-backed explanation. That explanation goes where the review is
  recorded.
- **Re-review only for cause.** After a focused recheck of a fix, another review is requested
  only for a material change, new evidence, or a credible blocker that is still unresolved.
- **A real blocker is isolated.** If one remains, the affected change is split out or
  deferred, and independent work keeps moving.
- **CI and merge gates stay.** Nothing here relaxes required checks or the need for the
  repository owner's authorization to merge, tag or publish.

## Stack Fleet

**Astra 6.3** leads Stack Fleet, sets the scope and order of work, and makes engineering
and review decisions using the evidence above. The lead can implement, test and review
a change directly.

Stack pull requests for one workstream in a single chain. Describe the checks performed
and identify any commits that received independent review.

## Cloud sandboxes (Boat)

Use a Boat sandbox for full Linux test suites, untrusted code, Docker, and long jobs.
macOS tests, speed measurements and an author's own targeted builds stay on this Mac.
Docs: https://docs.boat.dev/llms.txt. Prices and limits: run `boat limits`; never quote prices from memory.

- Create: `id=$(boat new --json | jq -r 'select(.event=="ready") | .id')`
- One-shot job: `boat run --push . -- npm test` (new sandbox, run, cost, delete; exits with the test exit code; copies files as `boat push` does)
- Run: `boat exec "$id" --cwd my-app "npm test"` (30 s timeout; `--timeout 0` = no limit)
- Server: `boat exec "$id" --detach "npm run dev"`, then `boat exec "$id" --status <pid>`
- Copy files: `boat push "$id" ./my-app` (to /home/user/my-app; in a git repository every file git does not ignore, **untracked ones such as `.env` too**) or clone the repo inside the sandbox
- Public URL for a port: `boat ssh "$id" "host 3000 --private"`
- Always pass the sandbox id. `current` does not work in a non-interactive shell.
- When done: `boat stop "$id"` (keeps the disk for at least 14 days) or `boat delete "$id" --yes` (erases it)

### Linux checks of a commit

`scripts/ci/linux-vm.sh [<commit>]` runs the steps of CI's Linux job on one local commit, on a
Boat VM. It prints the failing tests and the times, and exits 0 only when
everything passed. Prefer it to a full suite on this Mac.

- It sends only what git tracks in the commit. Commit first; a local commit is enough.
- It resumes the VM and stops it again. Leave that to it: an idle VM costs money.
  `STACK_VM_KEEP=1` keeps the VM for the next run, for an hour at most.
- Runs on one VM wait for each other. The default is `stack-suite`; `STACK_VM=<name>` picks another, so
  that several commits are checked at once. To make one:
  `boat new --name <name> --personal --no-env --ttl 3600`. The first run prepares it.
- Never put credentials, `.env` files or keys on a VM that runs tests, and never buy or upgrade a Boat plan.
- The owner allows one exception: a VM of its own that is the host of a project (`docs/controller.md`) may have a Modal login
  that is made on it and for it alone. Never copy a login to it. Revoke that login and delete the VM when the trial is over.
- It covers x64 Linux only. On a Mac, `scripts/ci/check.sh clippy rust` runs the steps of CI's other job.
