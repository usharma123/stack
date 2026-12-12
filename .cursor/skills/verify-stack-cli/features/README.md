# Stack verification map

Follow the launch, doctor, evidence, and cleanup instructions in [the skill](../SKILL.md). Every feature runs from a disposable native fixture. Record the scenario result and any missing prerequisite.

- [Independent checkouts](independent-checkouts.md)
- [Service identity](service-identity.md)
- [Leases](leases.md)
- [MCP](mcp.md)
- [Configuration generations](configuration-generation.md)
- [Deleted checkouts](deleted-project.md)
- [Occupied ports](occupied-port.md)
- [Field regressions](field-regressions.md)
- [Locale-independent Postgres](locale-independent-postgres.md)
- [Port isolation](port-isolation.md)
- [Run and logs](run-and-logs.md)

## Excluded scenarios

These numbered scenarios have no page and no `drive.sh` case; CI runs them with the rest (`tests/e2e/native.sh` with no scenario). `tests/cli-skill.test.mjs` checks that every numbered scenario is either mapped or listed here.

- `5-oci`: publishes bundles to an OCI registry and pulls them back, which needs a registry at `STACK_E2E_REGISTRY`. CI starts one in Docker on its Linux entries and reports the scenario skipped on macOS. This skill runs without Docker, and without a registry `native.sh` records the scenario as skipped, which `drive.sh` counts as not passed. The OCI client's rules are checked by the `oci::tests` in `verify-stack-bundles`' Rust tests. Map it once the skill has a registry that needs no Docker.
- `8-identity-probe`, `10-secrets`, `16-task-deadline`: a custom service's identity probe, secrets granted through fnox, and the deadline of a task's process group. Each depends on what the runtime replacing mise will do; they are mapped with that work.
