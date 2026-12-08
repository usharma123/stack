# Locale-independent Postgres

Create a UTF-8 Postgres cluster on a first `up` run under `LC_ALL=C`.

## Sub-features

A first `up` under `LC_ALL=C`, the one caller locale the scenario tries, succeeds without warnings and creates a `UTF8` cluster with the `C.UTF-8` collation; a stored `Zoë Café ✓` reads back with `length` 10 and `octet_length` 14, so it was stored as characters, not bytes.

## How to get to it (user POV)

`stack up` and `stack exec --require postgres -- <command>` with `LC_ALL=C`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 12-locale-independent-postgres`. The checkout `appL` declares only the Postgres preset and needs nothing from `1-independent-checkouts`; it runs after it like the others.

## Gotchas

Before the fix, a first `up` with no UTF-8 locale (CI, `env -i`, containers) created a `SQL_ASCII` cluster, so the same commit passed on a laptop and failed in CI.
