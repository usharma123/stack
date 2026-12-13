# Security

## Reporting a vulnerability

Please report a suspected vulnerability privately to the maintainers through the repository's
host, not in a public issue, pull request or discussion. Include the Stack version
(`stack --version`), the platform, and the steps that show the problem. There is no dedicated
security contact, response time or disclosure timeline yet.

## Supported versions

Stack is early (0.x) and has no support or backport policy for older releases.

## What Stack protects, and what it does not

Stack keeps checkouts from reaching each other's services and data by mistake. It is not a
security boundary between users or processes on one machine:

- Default presets trust the host. Any local user can connect to PostgreSQL and Valkey by
  default. CockroachDB uses `--insecure` and SpiceDB uses a development key.
  Mailpit accepts any SMTP credentials, including none, over plaintext. Use synthetic
  mail and test credentials. Meilisearch, Qdrant and Temporal allow unauthenticated access.
- [Authenticated local endpoints](docs/user/local-endpoints.md) require a new password per
  PostgreSQL or Valkey launch. The Unix option also disables TCP, restricts the socket and
  its parent to the owner, and checks the peer before Stack sends credentials. Loopback
  TCP has no encryption. Valkey receives its password before it identifies its data directory.
- Stack keeps live credentials under the checkout's supervisor in private files and injects
  them into authorized children. Shell exports load them locally. A process with your user
  privileges can read the files and run commands. Restrict access to PostgreSQL backups,
  which can include the salted verifier. Logs and captured output filter exact values,
  with [limits](docs/user/local-endpoints.md#files-logs-and-backups).
- Stack, its supervisors, services, tasks and `stack mcp` run as your user. Anything else
  running as you can read or change Stack's state, including the plaintext `0600`
  [secret store](docs/user/secrets.md), and can call fnox independently. Grants limit which
  values Stack injects into a service, task or command.
- Bundles are code you run: their tasks, setup commands, probes and services run with your
  privileges.
- MCP roots and `dir` choose the checkout. [`stack mcp --scope DIR`](docs/user/agents.md#restrict-checkout-selection)
  restricts that choice and disables fleet and shared snapshot operations. Commands still
  run with your filesystem access. Unscoped label-based purges need `--allow-host-purge`.

The read-only `security` row in [stack doctor](docs/user/commands.md#doctor-and-setup)
reports host capabilities. It never gates the command. A successful report does not mean
Stack applies an OS sandbox.

The full model, with what each guarantee covers on which platform, is in
[docs/user/guarantees.md](docs/user/guarantees.md#security-model).
