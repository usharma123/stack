# Agents working in this repository

This file holds rules for coding agents and the people directing them. User-facing
documentation about Stack's own agent features is in `docs/user/agents.md`.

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
