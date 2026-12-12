# Service identity

Keep commands from using a service owned by another checkout.

## Sub-features

Withhold endpoints on a stopped or stale checkout and reject a custom service that answers for a different instance.

## How to get to it (user POV)

`stack up`, `stack status --json`, and `stack exec --require postgres -- <command>`.

## Driving it with the native harness

Use the prerequisites in [the skill](../SKILL.md). Run `.cursor/skills/verify-stack-cli/drive.sh 2-wrong-instance`.

Scenario 2 checks the poisoned URL, inherited libpq overrides, refusal of a required command and stale status after an edit. It starts a foreign PostgreSQL server on port 5432.

Run `.cursor/skills/verify-stack-cli/drive.sh 8-identity-probe` for the custom service. After a verified launch, appG’s probe reaches appF. Expect `wrong_instance`, a refused required command and an `up` timeout. AppF stays healthy.

## Gotchas

The timeout in scenario 8 is intentional. Check the reason in both status reports, before and after it.
