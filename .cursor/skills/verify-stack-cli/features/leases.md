# Leases

Limit how long a checkout's services remain running.

## Sub-features

Expire and renew TTLs, reap expired sessions, and tie service lifetime to an owner process.

## How to get to it (user POV)

`stack up --ttl`, `stack renew`, `stack up --owner-pid`, `stack gc`, and `stack status`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 3-leases`.

An active `exec` keeps PostgreSQL available through idle expiry. A dead owner makes the session unhealthy. Check the recorded PIDs after `gc` and `gc --watch` reclaim expired sessions.

## Gotchas

Use an idle host when investigating timing failures.
