# Stack docs

## Using Stack

- [Install and first run](user/install.md)
- [Coding agents: JSON output and MCP](user/agents.md)
- [Bundles and `stack.toml`](user/bundles.md)
- [Command reference](user/commands.md)
- [Error codes](user/errors.md)
- [Worktrees and sandboxes](user/worktrees.md)
- [Authenticated local endpoints](user/local-endpoints.md)
- [Service data: init tasks and snapshots](user/data.md)
- [Secrets](user/secrets.md)
- [Agent skills](user/skills.md)
- [Service identity probes](user/identity-probes.md)
- [Publishing bundles to OCI registries](user/registries.md)
- [What Stack guarantees](user/guarantees.md)
- [Release notes for 0.2.0](releases/v0.2.0.md): upgrading from 0.1

---

## Working on Stack

Start with the [development runbook](operations/development.md).

- [Design](DESIGN.md): what Stack owns, the session model, and why
- [Release](RELEASING.md)
- [AgentDX benchmark](../bench/README.md): matched agent tasks, Stack against an existing setup
- [AgentDX hands-on findings, 2026-10-20](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/agentdx-20261020/SYNTHESIS.md), measured on
  Stack 0.1.22
- [Pilot protocol](pilot-protocol.md): how agent concurrency is measured
- Historical, from Stack 0.1.x: [competitor evaluation](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/REPORT.md), the retired
  [26-tool benchmark](https://github.com/usharma123/stack/blob/v0.3.1/eval/archive/competitor-20261006/README.md)

[Repository home](../README.md)
