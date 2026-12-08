# Locale-independent Postgres

Create the same Postgres cluster from the same commit, whatever the caller's locale.

## Sub-features

A first `up` under `LC_ALL=C` (no UTF-8 locale) succeeds without warnings and creates a `UTF8` cluster with the `C.UTF-8` collation; text round-trips as characters (`length` 10 and `octet_length` 14 for `Zoë Café ✓`).

## How to get to it (user POV)

`stack up` and `stack exec --require postgres -- <command>` with `LC_ALL=C`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 12-locale-independent-postgres`. The checkout `appL` declares only the Postgres preset and needs nothing from `1-independent-checkouts`; it runs after it like the others.

## Gotchas

Before the fix, such an `up` created a `SQL_ASCII` cluster, so the same commit passed on a laptop and failed in CI, containers or under `env -i`.
