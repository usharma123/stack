# Stack verification map

Follow the launch, doctor, evidence, and cleanup instructions in [the skill](../SKILL.md). Every feature runs from a disposable native fixture. Record the scenario result and any missing prerequisite.

- [Independent checkouts](independent-checkouts.md)
- [Service identity](service-identity.md)
- [Leases](leases.md)
- [MCP](mcp.md)
- [Configuration generations](configuration-generation.md)
- [Deleted checkouts](deleted-project.md)
- [Occupied ports](occupied-port.md)
- [Secret grants](secrets.md)
- [Field regressions](field-regressions.md)
- [Locale-independent Postgres](locale-independent-postgres.md)
- [Port isolation](port-isolation.md)
- [Run and logs](run-and-logs.md)

## Excluded scenarios

- `5-oci` needs a disposable registry. Set `STACK_E2E_REGISTRY` to its host and port and run `bash tests/e2e/native.sh target/debug/stack 1-independent-checkouts 5-oci`. The scenario publishes and retrieves fixture bundles. Linux CI starts a local registry. Without one the harness reports a skip.
